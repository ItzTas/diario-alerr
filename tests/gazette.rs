mod support;

use std::collections::HashMap;
use std::error::Error;
use std::future::Future;
use std::io;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::routing::get;
use chrono::{DateTime, NaiveDate, Utc};
use diario_alerr::domain::Edition;
use diario_alerr::gazette::{Client, GazetteError, HTTP_TIMEOUT};
use futures_util::stream::{self, StreamExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use support::gazette_site::{GazetteSite, SiteEdition};
use support::pdf::pdf;
use support::require_pdftotext;

struct TestServer {
    url: String,
    task: JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(router: Router) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });
    TestServer { url, task }
}

fn utc(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("timestamp")
        .to_utc()
}

fn day(raw: &str) -> NaiveDate {
    raw.parse().expect("a day")
}

fn blank_edition(id: i64, raw_day: &str, number: i64, letter: &'static str) -> SiteEdition {
    SiteEdition {
        id,
        day: day(raw_day),
        number,
        letter,
        pages: vec![],
    }
}

fn edition_five() -> SiteEdition {
    SiteEdition {
        id: 5,
        day: day("2026-11-06"),
        number: 4763,
        letter: "",
        pages: vec![
            "Mesa Diretora".to_owned(),
            "Nomeacao de PAULO SANTOS".to_owned(),
        ],
    }
}

fn edition_at(url: String) -> Edition {
    Edition {
        id: 5,
        published: utc("2026-11-06T20:00:00Z"),
        url,
        title: String::new(),
    }
}

fn terms() -> Vec<String> {
    vec!["Paulo Santos".to_owned()]
}

async fn within_client_timeout<T>(work: impl Future<Output = T>) -> T {
    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(30), work)
        .await
        .expect("the request ended");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    result
}

fn assert_timeout(error: &GazetteError) {
    let mut cause: Option<&dyn Error> = Some(error);
    while let Some(current) = cause {
        if current
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
        {
            return;
        }
        cause = current.source();
    }
    panic!("not a timeout: {error}");
}

#[test]
fn fake_pdf_matches_go() {
    let golden = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/golden/fake.pdf"
    ));
    assert_eq!(
        pdf(&["Mesa Diretora", "Nomeacao de (PAULO) \\ SANTOS"]),
        golden
    );
}

#[tokio::test]
async fn list_editions_reads_the_pages_back_to_the_cursors_day_in_publication_order() {
    let mut editions: Vec<SiteEdition> = (1..=25)
        .map(|n| blank_edition(100 + n, &format!("2026-10-{n:02}"), 4700 + n, ""))
        .collect();
    editions.push(blank_edition(90, "2026-10-20", 4720, "A"));
    let site = GazetteSite::start(editions).await;
    let client = Client::new(site.api_url(), HTTP_TIMEOUT).unwrap();

    let listed = client
        .list_editions(utc("2026-10-12T14:42:47Z"))
        .await
        .unwrap();

    let titles: Vec<&str> = listed
        .iter()
        .map(|edition| edition.title.as_str())
        .collect();
    assert_eq!(
        titles,
        [
            "No. 4712",
            "No. 4713",
            "No. 4714",
            "No. 4715",
            "No. 4716",
            "No. 4717",
            "No. 4718",
            "No. 4719",
            "No. 4720",
            "No. 4720A",
            "No. 4721",
            "No. 4722",
            "No. 4723",
            "No. 4724",
            "No. 4725",
        ]
    );
    assert_eq!(
        listed[0],
        Edition {
            id: 112,
            published: utc("2026-10-12T04:00:00Z"),
            url: site.pdf_url(112),
            title: "No. 4712".to_owned(),
        }
    );
    assert_eq!(
        site.queries(),
        ["q=de&ordem=data&page=1", "q=de&ordem=data&page=2"]
    );
}

#[tokio::test]
async fn list_editions_is_empty_when_nothing_is_newer_than_the_cursor() {
    let site = GazetteSite::start(vec![edition_five()]).await;
    let client = Client::new(site.api_url(), HTTP_TIMEOUT).unwrap();

    let listed = client
        .list_editions(utc("2026-11-07T20:00:00Z"))
        .await
        .unwrap();

    assert_eq!(listed, []);
}

#[tokio::test]
async fn list_editions_accepts_only_200() {
    let router = Router::new().route("/", get(|| async { StatusCode::NO_CONTENT }));
    let server = serve(router).await;
    let client = Client::new(server.url.clone(), HTTP_TIMEOUT).unwrap();

    let error = client.list_editions(Utc::now()).await.unwrap_err();

    assert!(error.to_string().contains("204 No Content"), "{error}");
}

#[tokio::test]
async fn scan_finds_terms_in_the_pdf_pages() {
    if !require_pdftotext() {
        return;
    }
    let site = GazetteSite::start(vec![edition_five()]).await;
    let client = Client::new(site.api_url(), HTTP_TIMEOUT).unwrap();

    let hits = client
        .scan(&edition_at(site.pdf_url(5)), &terms())
        .await
        .unwrap()
        .expect("hits");

    assert_eq!(
        hits.pages,
        HashMap::from([("Paulo Santos".to_owned(), vec![2])])
    );
}

#[tokio::test]
async fn scan_reports_a_missing_pdf() {
    let site = GazetteSite::start(vec![]).await;
    let client = Client::new(site.api_url(), HTTP_TIMEOUT).unwrap();

    let error = client
        .scan(&edition_at(site.pdf_url(99)), &terms())
        .await
        .unwrap_err();

    assert!(error.to_string().contains("404 Not Found"), "{error}");
}

#[tokio::test]
async fn stalled_download_fails_within_the_client_timeout() {
    let site = GazetteSite::start(vec![edition_five()]).await;
    let client = Client::new(site.api_url(), Duration::from_secs(1)).unwrap();
    site.stall();

    let result = within_client_timeout(client.scan(&edition_at(site.pdf_url(5)), &terms())).await;

    let error = result.unwrap_err();
    assert_timeout(&error);
    let prefix = format!("download {}: ", site.pdf_url(5));
    assert!(error.to_string().starts_with(&prefix), "{error}");
}

#[tokio::test]
async fn stalled_listing_fails_within_the_client_timeout() {
    let site = GazetteSite::start(vec![edition_five()]).await;
    let client = Client::new(site.api_url(), Duration::from_secs(1)).unwrap();
    site.stall();

    let result = within_client_timeout(client.list_editions(utc("2026-11-01T00:00:00Z"))).await;

    let error = result.unwrap_err();
    assert_timeout(&error);
    assert!(
        error.to_string().starts_with("decode edition list: "),
        "{error}"
    );
    assert_eq!(site.queries().len(), 1);
}

#[tokio::test]
async fn a_broken_listing_body_reads_as_a_decode_error() {
    let router = Router::new().route(
        "/",
        get(|| async {
            let first = stream::iter([Ok::<_, io::Error>("[{")]);
            let broken = stream::once(async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Err(io::Error::other("connection lost"))
            });
            Body::from_stream(first.chain(broken))
        }),
    );
    let server = serve(router).await;
    let client = Client::new(server.url.clone(), HTTP_TIMEOUT).unwrap();

    let error = client.list_editions(Utc::now()).await.unwrap_err();

    assert!(
        error.to_string().starts_with("decode edition list: "),
        "{error}"
    );
    assert!(error.source().is_some(), "{error}");
}

#[tokio::test]
async fn a_stalled_site_sends_headers_and_a_first_chunk_then_nothing() {
    let site = GazetteSite::start(vec![edition_five()]).await;
    site.stall();
    let http = reqwest::Client::new();

    for (url, first_chunk) in [
        (site.pdf_url(5), &b"%PDF-1.4\n"[..]),
        (site.api_url(), &b"{"[..]),
    ] {
        let mut response = http.get(&url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let chunk = response.chunk().await.unwrap().expect("a first chunk");
        assert_eq!(&chunk[..], first_chunk);
        let rest = tokio::time::timeout(Duration::from_millis(300), response.chunk()).await;
        assert!(rest.is_err(), "{url}: the body went on");
    }
}
