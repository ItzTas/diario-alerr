use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Datelike, Utc};
use reqwest::{Certificate, Response, StatusCode};
use serde::Deserialize;

use crate::config::go_quote;
use crate::domain::Edition;
use crate::pdf::download_pages;
use crate::text::{Hits, capped, find_terms, normalize};
use crate::timestamp::{gazette_day_start, parse_gazette_day};

const USER_AGENT: &str = concat!("diario-alerr/", env!("CARGO_PKG_VERSION"));
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
// The site has no public list of editions, only a search that needs a term. Every edition with
// readable text contains this one.
const LISTING_TERM: &str = "de";
const MAX_PAGES: u32 = 100;
const MAX_LISTING_BYTES: usize = 4 << 20;

pub struct Client {
    http: reqwest::Client,
    api_url: String,
}

#[derive(Debug, thiserror::Error)]
pub enum GazetteError {
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("GET {url}: {status}")]
    Status { url: String, status: StatusCode },
    #[error("decode edition list: {0}")]
    Decode(String),
    #[error("decode edition list: {0}")]
    ListingBody(#[source] reqwest::Error),
    #[error("edition list: more than {limit} pages")]
    TooManyPages { limit: u32 },
    #[error("edition list: the search found no edition at all")]
    NoEditions,
    #[error("edition list: response larger than {}", byte_size(*.limit))]
    ListingTooLarge { limit: usize },
    #[error("edition {edition}: data_publicacao {} is not a date", go_quote(.raw))]
    Date { edition: i64, raw: String },
    #[error("download {url}: {source}")]
    Download { url: String, source: reqwest::Error },
    #[error("download {url}: larger than {}", byte_size(*.limit))]
    PdfTooLarge { url: String, limit: usize },
    #[error("create temp file: {0}")]
    CreateTempFile(#[source] std::io::Error),
    #[error("write {file}: {source}")]
    WriteTempFile {
        file: String,
        source: std::io::Error,
    },
    #[error("pdftotext: {0}")]
    Pdftotext(String),
    #[error("pdftotext: more than {} of text", byte_size(*.limit))]
    TooMuchText { limit: usize },
}

#[derive(Deserialize)]
struct Listing {
    data: Vec<ListedEdition>,
    meta: ListingMeta,
}

#[derive(Deserialize)]
struct ListingMeta {
    last_page: u32,
}

#[derive(Deserialize)]
struct ListedEdition {
    id: i64,
    numero: i64,
    letra: Option<String>,
    edicao: String,
    data_publicacao: String,
    url: String,
}

type PublicationOrder = (DateTime<Utc>, i64, String, i64);

impl Client {
    pub fn new(api_url: String, timeout: Duration) -> Result<Client, GazetteError> {
        let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .map(|root| Certificate::from_der(root))
            .collect::<Result<Vec<_>, _>>()?;
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(timeout)
            .gzip(true)
            .tls_certs_only(roots)
            .build()?;
        Ok(Client { http, api_url })
    }

    pub async fn list_editions(&self, after: DateTime<Utc>) -> Result<Vec<Edition>, GazetteError> {
        self.list_editions_within(after, MAX_PAGES, MAX_LISTING_BYTES)
            .await
    }

    async fn list_editions_within(
        &self,
        after: DateTime<Utc>,
        max_pages: u32,
        max_bytes: usize,
    ) -> Result<Vec<Edition>, GazetteError> {
        let first_day = gazette_day_start(after);
        let mut editions = BTreeMap::new();
        for page in 1..=max_pages {
            let listing = self.fetch_page(page, max_bytes).await?;
            // The archive goes back decades, so an empty search is a broken one.
            if page == 1 && listing.data.is_empty() {
                return Err(GazetteError::NoEditions);
            }
            let mut last = page >= listing.meta.last_page || listing.data.is_empty();
            for listed in listing.data {
                let (order, edition) = listed.edition()?;
                if edition.published < first_day {
                    last = true;
                    continue;
                }
                editions.insert(order, edition);
            }
            if last {
                return Ok(editions.into_values().collect());
            }
        }
        Err(GazetteError::TooManyPages { limit: max_pages })
    }

    pub async fn scan(
        &self,
        edition: &Edition,
        terms: &[String],
    ) -> Result<Option<Hits>, GazetteError> {
        let pages = download_pages(&self.http, &edition.url).await?;
        let normalized: Vec<String> = pages.iter().map(|page| normalize(page)).collect();
        Ok(find_terms(&normalized, terms))
    }

    async fn fetch_page(&self, page: u32, max_bytes: usize) -> Result<Listing, GazetteError> {
        let url = format!("{}?q={LISTING_TERM}&ordem=data&page={page}", self.api_url);
        let response = get(&self.http, &url).await?;
        let body = read_listing(response, max_bytes).await?;
        decode_listing(&body)
    }
}

pub(crate) async fn get(http: &reqwest::Client, url: &str) -> Result<Response, GazetteError> {
    let response = http
        .get(url)
        .send()
        .await
        .map_err(|error| GazetteError::Http(without_long_url(error)))?;
    let status = response.status();
    if status != StatusCode::OK {
        return Err(GazetteError::Status {
            url: capped(url),
            status,
        });
    }
    Ok(response)
}

pub(crate) fn without_long_url(error: reqwest::Error) -> reqwest::Error {
    let long = error
        .url()
        .is_some_and(|url| capped(url.as_str()) != url.as_str());
    if !long {
        return error;
    }
    error.without_url()
}

async fn read_listing(mut response: Response, limit: usize) -> Result<Vec<u8>, GazetteError> {
    let too_large = GazetteError::ListingTooLarge { limit };
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| GazetteError::ListingBody(without_long_url(error)))?
    {
        if body.len() + chunk.len() > limit {
            return Err(too_large);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn byte_size(bytes: usize) -> String {
    let units = [(1 << 20, "MiB"), (1 << 10, "KiB")];
    for (unit, name) in units {
        if bytes >= unit && bytes.is_multiple_of(unit) {
            return format!("{} {name}", bytes / unit);
        }
    }
    format!("{bytes} bytes")
}

fn decode_listing(body: &[u8]) -> Result<Listing, GazetteError> {
    serde_json::from_slice(body).map_err(|error| GazetteError::Decode(capped(&error.to_string())))
}

impl ListedEdition {
    fn edition(self) -> Result<(PublicationOrder, Edition), GazetteError> {
        let parsed = parse_gazette_day(&self.data_publicacao);
        let Some(published) = parsed.filter(|published| published.year() >= 1) else {
            return Err(GazetteError::Date {
                edition: self.id,
                raw: capped(&self.data_publicacao),
            });
        };
        let letter = self.letra.unwrap_or_default();
        let edition = Edition {
            id: self.id,
            published,
            url: self.url,
            title: format!("No. {}", self.edicao),
        };
        Ok(((published, self.numero, letter, self.id), edition))
    }
}

impl crate::monitor::Gazette for Client {
    fn list_editions(
        &self,
        after: DateTime<Utc>,
    ) -> impl Future<Output = Result<Vec<Edition>, GazetteError>> + Send {
        Client::list_editions(self, after)
    }

    fn scan(
        &self,
        edition: &Edition,
        terms: &[String],
    ) -> impl Future<Output = Result<Option<Hits>, GazetteError>> + Send {
        Client::scan(self, edition, terms)
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::Router;
    use axum::body::{Body, Bytes};
    use axum::http::{HeaderMap, Uri};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use chrono::{DateTime, Utc};
    use futures_util::stream::{self, StreamExt};
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::{Client, GazetteError, HTTP_TIMEOUT, MAX_LISTING_BYTES, MAX_PAGES, decode_listing};
    use crate::domain::Edition;
    use crate::store::chain_text;

    fn utc(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw).unwrap().to_utc()
    }

    fn body(day: &str, last_page: u32) -> String {
        json!({
            "data": [{
                "id": 5010,
                "numero": 4788,
                "letra": "A",
                "edicao": "4788A",
                "data_publicacao": day,
                "suplementar": true,
                "url": "https://x/5010/pdf",
                "trechos": [],
            }],
            "meta": {"current_page": 1, "last_page": last_page, "total": 1},
        })
        .to_string()
    }

    fn only_edition(body: &str) -> Result<Edition, GazetteError> {
        let listed = decode_listing(body.as_bytes())?.data.pop().unwrap();
        listed.edition().map(|(_, edition)| edition)
    }

    #[test]
    fn a_listed_edition_starts_its_day_in_roraima() {
        assert_eq!(
            only_edition(&body("2026-12-16", 1)).unwrap(),
            Edition {
                id: 5010,
                published: utc("2026-12-16T04:00:00Z"),
                url: "https://x/5010/pdf".to_owned(),
                title: "No. 4788A".to_owned(),
            }
        );
        let without_letter = body("2026-12-16", 1).replace(r#""letra":"A""#, r#""letra":null"#);
        assert!(only_edition(&without_letter).is_ok());
    }

    #[test]
    fn editions_need_a_date_from_year_1() {
        assert_eq!(
            only_edition(&body("0001-01-01", 1)).unwrap().published,
            utc("0001-01-01T04:00:00Z")
        );
        for day in ["", "yesterday", "0000-06-01", "2026-12-16T10:00:00"] {
            let error = only_edition(&body(day, 1)).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("edition 5010: data_publicacao \"{day}\" is not a date")
            );
        }
    }

    #[test]
    fn answers_of_another_shape_are_refused() {
        for body in [
            "",
            "<!DOCTYPE html><html></html>",
            "null",
            "[]",
            r#"{"data": []}"#,
            r#"{"data": [{"id": 1}], "meta": {"last_page": 1}}"#,
        ] {
            let error = only_edition(body).unwrap_err();
            assert!(
                error.to_string().starts_with("decode edition list: "),
                "{body:?}: {error}"
            );
        }
    }

    #[test]
    fn long_listing_values_are_cut_in_errors() {
        let long = "9".repeat(100_000);
        let long_id = body("2026-12-16", 1).replace(":5010,", &format!(":\"{long}\","));
        for body in [body(&long, 1), long_id] {
            let error = only_edition(&body).unwrap_err();
            let text = chain_text(&error);
            assert!(text.chars().count() < 1000, "{} characters", text.len());
            assert!(text.contains(&format!("{}…", "9".repeat(250))), "{text}");
        }
    }

    async fn promptly<T>(work: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), work)
            .await
            .expect("the call returned promptly")
    }

    async fn serve(router: Router) -> Client {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Client::new(url, HTTP_TIMEOUT).unwrap()
    }

    fn page_of(uri: &Uri) -> u32 {
        uri.query()
            .unwrap_or_default()
            .split('&')
            .find_map(|pair| pair.strip_prefix("page="))
            .and_then(|page| page.parse().ok())
            .expect("a page parameter")
    }

    async fn listing(respond: fn(u32) -> Response) -> (Client, Arc<AtomicUsize>) {
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
        let router = Router::new().route(
            "/",
            get(move |uri: Uri| {
                let counted = Arc::clone(&counted);
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    respond(page_of(&uri))
                }
            }),
        );
        (serve(router).await, requests)
    }

    fn after() -> DateTime<Utc> {
        utc("2026-12-01T00:00:00Z")
    }

    #[tokio::test]
    async fn listings_with_too_many_recent_pages_stop_with_an_error() {
        let (client, requests) = listing(|_| body("2026-12-16", 1000).into_response()).await;

        let error = promptly(client.list_editions_within(after(), 3, MAX_LISTING_BYTES))
            .await
            .unwrap_err();

        assert_eq!(error.to_string(), "edition list: more than 3 pages");
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn an_empty_page_after_the_first_ends_the_listing() {
        let (client, requests) = listing(|number| {
            if number == 1 {
                return body("2026-12-16", 50).into_response();
            }
            r#"{"data": [], "meta": {"last_page": 50}}"#.into_response()
        })
        .await;

        let editions = promptly(client.list_editions(after())).await.unwrap();

        assert_eq!(editions.len(), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_search_without_any_edition_is_an_error() {
        let (client, _) =
            listing(|_| r#"{"data": [], "meta": {"last_page": 1}}"#.into_response()).await;

        let error = promptly(client.list_editions(after())).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "edition list: the search found no edition at all"
        );
    }

    #[tokio::test]
    async fn listing_bodies_above_the_limit_are_refused_while_streaming() {
        let (client, _) = listing(|_| {
            let blank = Bytes::from_static(&[b' '; 4096]);
            let body = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"{"))])
                .chain(stream::repeat(Ok(blank)).take(256))
                .chain(stream::pending());
            Body::from_stream(body).into_response()
        })
        .await;

        let error = promptly(client.list_editions_within(after(), MAX_PAGES, 64 << 10))
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "edition list: response larger than 64 KiB"
        );
    }

    #[tokio::test]
    async fn listing_bodies_announced_above_the_limit_are_refused_before_reading() {
        let (client, _) = listing(|_| {
            let body = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
            ([("Content-Length", "1048576")], body).into_response()
        })
        .await;

        let error = promptly(client.list_editions_within(after(), MAX_PAGES, 64 << 10))
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "edition list: response larger than 64 KiB"
        );
    }

    #[tokio::test]
    async fn requests_name_the_monitor_and_its_version() {
        let (agents, mut received) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route(
            "/",
            get(move |headers: HeaderMap| async move {
                let agent = headers.get("user-agent").cloned();
                agents.send(agent).expect("record the user agent");
                body("2026-12-16", 1)
            }),
        );
        let client = serve(router).await;

        promptly(client.list_editions(after())).await.unwrap();

        let agent = received.recv().await.expect("a request").expect("a header");
        assert_eq!(agent, "diario-alerr/2.6.1");
    }

    #[test]
    fn listing_bounds_read_as_the_production_limits() {
        let pages = GazetteError::TooManyPages { limit: MAX_PAGES };
        let bytes = GazetteError::ListingTooLarge {
            limit: MAX_LISTING_BYTES,
        };

        assert_eq!(pages.to_string(), "edition list: more than 100 pages");
        assert_eq!(
            bytes.to_string(),
            "edition list: response larger than 4 MiB"
        );
        assert_eq!(super::byte_size(1500), "1500 bytes");
    }
}
