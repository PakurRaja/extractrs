use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

use assert_cmd::Command;
use predicates::prelude::*;

#[test]
fn displays_help_without_network_access() {
    Command::cargo_bin("extractrs")
        .expect("binary should build")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--format"))
        .stdout(predicate::str::contains("--batch"))
        .stdout(predicate::str::contains("--metadata-only"))
        .stdout(predicate::str::contains("--chunk-size"))
        .stdout(predicate::str::contains("--schema"))
        .stdout(predicate::str::contains("--ocr"))
        .stdout(predicate::str::contains("--extract-linked-documents"))
        .stdout(predicate::str::contains("--from-date"))
        .stdout(predicate::str::contains("--to-date"));
}

#[test]
fn requires_a_url_or_batch_file() {
    Command::cargo_bin("extractrs")
        .expect("binary should build")
        .assert()
        .failure()
        .stderr(predicate::str::contains("provide at least one URL"));
}

#[test]
fn rejects_overlap_that_is_not_smaller_than_chunk_size_before_fetching() {
    Command::cargo_bin("extractrs")
        .expect("binary should build")
        .args([
            "https://example.com",
            "--chunk-size",
            "10",
            "--overlap",
            "10",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--overlap must be smaller than --chunk-size",
        ));
}

#[test]
fn rejects_invalid_schema_before_fetching() {
    Command::cargo_bin("extractrs")
        .expect("binary should build")
        .args(["https://example.com", "--schema", r#"{"price":"currency"}"#])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unsupported type 'currency'"));
}

#[test]
fn requires_both_dates_for_report_date_ranges() {
    Command::cargo_bin("extractrs")
        .expect("binary should build")
        .args([
            "https://example.com/report?upload_date=2083%2F08%2F22",
            "--from-date",
            "2083/08/22",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--to-date"));
}

#[test]
fn date_ranges_skip_failed_requests_and_keep_successful_pages() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("test server should bind");
    listener
        .set_nonblocking(true)
        .expect("test server should be nonblocking");
    let address = listener.local_addr().expect("test server address");
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut handled = 0;
        while handled < 2 && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    respond_to_report_request(&mut stream);
                    handled += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("test server failed: {error}"),
            }
        }
        assert_eq!(handled, 2, "expected requests for both dates");
    });

    let output = Command::cargo_bin("extractrs")
        .expect("binary should build")
        .args([
            format!("http://{address}/report?upload_date=2083%2F08%2F22"),
            "--from-date".to_owned(),
            "2083/08/22".to_owned(),
            "--to-date".to_owned(),
            "2083/08/23".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
            "--quiet".to_owned(),
        ])
        .output()
        .expect("CLI should run");
    server.join().expect("test server should finish");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("skipping failed date-range request"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Successful report date"));
}

fn respond_to_report_request(stream: &mut TcpStream) {
    let mut request = [0; 4096];
    let read = stream
        .read(&mut request)
        .expect("request should be readable");
    let request = String::from_utf8_lossy(&request[..read]);
    let failed = request.contains("upload_date=2083%2F08%2F22");
    let (status, body) = if failed {
        ("503 Service Unavailable", "Unavailable")
    } else {
        (
            "200 OK",
            "<html><body><main><p>Successful report date</p></main></body></html>",
        )
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .expect("response should be written");
}
