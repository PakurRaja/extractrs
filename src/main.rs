mod cli;
mod convert;
mod document;
mod error;
mod extract;
mod fetch;
mod output;
mod rag;
mod schema;

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use cli::Cli;
use extract::ExtractOptions;
use fetch::Fetcher;
use indicatif::{ProgressBar, ProgressStyle};
use nepdate::{NepaliDate, NepaliDateRange};
use tokio::{sync::Semaphore, task::JoinSet};
use tracing::info;
use url::Url;

const DEFAULT_USER_AGENT: &str = concat!("extractrs/", env!("CARGO_PKG_VERSION"));
const MAX_DATE_RANGE_DAYS: u32 = 367;
const MAX_DATE_RANGE_CONCURRENCY: usize = 2;

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    configure_logging(cli.verbose, cli.quiet);

    let date_range_mode = cli.from_date.is_some() || cli.to_date.is_some();
    let urls = if date_range_mode {
        anyhow::ensure!(
            cli.batch.is_none(),
            "Bikram Sambat date ranges cannot be combined with --batch"
        );
        anyhow::ensure!(
            cli.urls.len() == 1,
            "provide exactly one report URL when using --from-date and --to-date"
        );
        date_range_urls(
            &cli.urls[0],
            cli.from_date
                .as_deref()
                .context("--from-date is required")?,
            cli.to_date.as_deref().context("--to-date is required")?,
        )?
    } else {
        let mut urls = cli.urls.clone();
        if let Some(batch_path) = &cli.batch {
            urls.extend(read_urls(batch_path).await?);
        }
        urls
    };
    if urls.is_empty() {
        anyhow::bail!("provide at least one URL or a file with --batch");
    }
    let batch_mode = cli.batch.is_some() || urls.len() > 1;
    anyhow::ensure!(
        !(cli.format == cli::Format::Jsonl && cli.pretty),
        "--pretty cannot be used with --format jsonl"
    );
    if let Some(size) = cli.chunk_size {
        anyhow::ensure!(
            cli.overlap < size,
            "--overlap must be smaller than --chunk-size"
        );
    }

    let field_schema = if let Some(schema) = &cli.schema {
        let schema_text = if let Some(path) = schema.strip_prefix('@') {
            tokio::fs::read_to_string(path)
                .await
                .with_context(|| format!("could not read schema file {path}"))?
        } else {
            schema.clone()
        };
        Some(schema::parse_schema(&schema_text)?)
    } else {
        None
    };

    let fetcher = Fetcher::new(
        cli.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT),
        Duration::from_secs(cli.timeout),
    )?;
    let concurrency = Arc::new(Semaphore::new(if date_range_mode {
        MAX_DATE_RANGE_CONCURRENCY
    } else {
        8
    }));
    let progress = if batch_mode && !cli.quiet {
        let progress = ProgressBar::new(urls.len() as u64);
        progress.set_style(
            ProgressStyle::with_template(
                "{spinner:.green} [{bar:40.cyan/blue}] {pos}/{len} {msg}",
            )?
            .progress_chars("##-"),
        );
        Some(progress)
    } else {
        None
    };
    let mut jobs = JoinSet::new();
    for (index, url) in urls.iter().cloned().enumerate() {
        let fetcher = fetcher.clone();
        let concurrency = Arc::clone(&concurrency);
        let selector = cli.selector.clone();
        jobs.spawn(async move {
            let _permit = concurrency.acquire_owned().await?;
            info!(url = %url, "fetching webpage");
            let response = fetcher
                .fetch_bytes(&url)
                .await
                .with_context(|| format!("failed to fetch {url}"))?;
            let document_kind = document::kind(&url, response.content_type.as_deref());
            let page = if let Some(kind) = document_kind {
                let text = extract_document(kind, &response.bytes, cli.ocr, &url)
                    .with_context(|| format!("could not extract document from {url}"))?;
                document_page(&url, text)
            } else {
                let html = fetch::decode_html(&response.bytes, response.content_type.as_deref());
                let options = ExtractOptions {
                    selector: selector.as_deref(),
                };
                let mut page = extract::extract(&url, &html, &options)
                    .with_context(|| format!("could not extract content from {url}"))?;
                let extract_links = !cli.no_linked_documents;
                if extract_links {
                    for document_url in extract::linked_document_urls(&html, &url) {
                        let Ok(linked) = fetcher.fetch_bytes(&document_url).await else {
                            continue;
                        };
                        let Some(kind) =
                            document::kind(&document_url, linked.content_type.as_deref())
                        else {
                            continue;
                        };
                        if let Ok(text) =
                            extract_document(kind, &linked.bytes, cli.ocr, &document_url)
                        {
                            page.content.push_str("\n\n");
                            page.content.push_str(&text);
                            page.text.push_str("\n\n");
                            page.text.push_str(&text);
                            page.structured_content.push(extract::ContentItem::Heading {
                                title: document_title(&document_url),
                                level: 2,
                            });
                            page.structured_content
                                .push(extract::ContentItem::Text { text });
                        }
                    }
                }
                page
            };
            Ok::<_, anyhow::Error>((index, page))
        });
    }

    let mut pages: Vec<Option<extract::ExtractedPage>> =
        std::iter::repeat_with(|| None).take(urls.len()).collect();
    while let Some(result) = jobs.join_next().await {
        match result.context("batch worker task failed")? {
            Ok((index, page)) => {
                if let Some(progress) = &progress {
                    progress.set_message(urls[index].clone());
                    progress.inc(1);
                }
                pages[index] = Some(page);
            }
            Err(error) if date_range_mode => {
                eprintln!("warning: skipping failed date-range request: {error:#}");
                if let Some(progress) = &progress {
                    progress.set_message("skipped failed request");
                    progress.inc(1);
                }
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(progress) = progress {
        progress.finish_with_message("complete");
    }
    let pages = pages.into_iter().flatten().collect::<Vec<_>>();
    if date_range_mode && pages.is_empty() {
        anyhow::bail!(
            "all {} date-range requests failed; no output was written",
            urls.len()
        );
    }

    let rendered = output::render(
        &pages,
        cli.format,
        cli.pretty,
        cli.metadata_only,
        cli.chunk_size,
        cli.overlap,
        field_schema.as_ref(),
    )?;
    if let Some(path) = cli.output {
        tokio::fs::write(&path, rendered)
            .await
            .with_context(|| format!("could not write output file {}", path.display()))?;
    } else {
        print!("{rendered}");
    }
    Ok(())
}

fn date_range_urls(base_url: &str, from: &str, to: &str) -> Result<Vec<String>> {
    let start = from.parse::<NepaliDate>().with_context(|| {
        format!("invalid --from-date '{from}'; expected a valid BS date YYYY/MM/DD")
    })?;
    let end = to.parse::<NepaliDate>().with_context(|| {
        format!("invalid --to-date '{to}'; expected a valid BS date YYYY/MM/DD")
    })?;
    let range =
        NepaliDateRange::new(start, end).context("--from-date must be on or before --to-date")?;
    anyhow::ensure!(
        range.len() <= MAX_DATE_RANGE_DAYS,
        "date range cannot exceed {MAX_DATE_RANGE_DAYS} days"
    );

    let mut base = Url::parse(base_url).context("invalid report URL")?;
    let other_query_pairs = base
        .query_pairs()
        .filter(|(name, _)| name != "upload_date")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    {
        let mut query = base.query_pairs_mut();
        query.clear();
        query.extend_pairs(
            other_query_pairs
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
    }

    Ok(range
        .days()
        .map(|date| {
            let mut url = base.clone();
            url.query_pairs_mut()
                .append_pair("upload_date", &date.to_string());
            url.into()
        })
        .collect())
}

fn configure_logging(verbose: u8, quiet: bool) {
    if quiet || verbose == 0 {
        return;
    }
    let level = if verbose > 1 { "debug" } else { "info" };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

async fn read_urls(path: &PathBuf) -> Result<Vec<String>> {
    let file = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("could not read batch file {}", path.display()))?;
    Ok(file
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect())
}

fn extract_document(
    kind: document::DocumentKind,
    bytes: &[u8],
    ocr: bool,
    url: &str,
) -> Result<String> {
    match kind {
        document::DocumentKind::Pdf => document::extract_pdf(bytes, ocr),
        document::DocumentKind::Docx => document::extract_docx(bytes),
        document::DocumentKind::Doc => document::extract_doc(bytes),
        document::DocumentKind::Image => {
            if !ocr {
                return Ok(String::new());
            }
            let extension = url
                .split('?')
                .next()
                .and_then(|path| path.rsplit('.').next())
                .unwrap_or("png")
                .to_ascii_lowercase();
            document::extract_image(bytes, &extension)
        }
    }
}

fn document_page(url: &str, text: String) -> extract::ExtractedPage {
    let title = document_title(url);
    let markdown = text.lines().collect::<Vec<_>>().join("\n\n");
    extract::ExtractedPage {
        title: title.clone(),
        content: markdown.clone(),
        structured_content: vec![
            extract::ContentItem::Heading {
                title: title.clone(),
                level: 1,
            },
            extract::ContentItem::Text { text: text.clone() },
        ],
        url: url.to_owned(),
        metadata: extract::PageMetadata {
            author: None,
            description: None,
            site_name: None,
            language: None,
            published_time: None,
            modified_time: None,
            canonical_url: None,
            favicon: None,
            open_graph: std::collections::BTreeMap::new(),
        },
        text,
        structured_data: Vec::new(),
        html_fields: std::collections::BTreeMap::new(),
    }
}

fn document_title(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .path_segments()
                .and_then(|mut segments| segments.next_back().map(str::to_owned))
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| url.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_inclusive_bs_dates_and_preserves_other_query_parameters() {
        let urls = date_range_urls(
            "https://example.com/report?upload_date=2083%2F08%2F22&submit=Search",
            "2083/08/22",
            "2083/08/24",
        )
        .expect("date range should be valid");

        assert_eq!(urls.len(), 3);
        let parsed = urls
            .iter()
            .map(|url| {
                let url = Url::parse(url).expect("generated URL should be valid");
                let query = url.query_pairs().collect::<Vec<_>>();
                assert!(
                    query
                        .iter()
                        .any(|(name, value)| { name == "submit" && value == "Search" })
                );
                query
                    .into_iter()
                    .find(|(name, _)| name == "upload_date")
                    .expect("date parameter should exist")
                    .1
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(parsed, ["2083/08/22", "2083/08/23", "2083/08/24"]);
    }

    #[test]
    fn rejects_invalid_and_oversized_bs_date_ranges() {
        assert!(date_range_urls("https://example.com/report", "2083/13/01", "2083/13/02").is_err());
        assert!(date_range_urls("https://example.com/report", "2083/01/01", "2084/12/30").is_err());
    }
}
