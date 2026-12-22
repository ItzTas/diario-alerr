use std::cmp::Reverse;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::NaiveDate;
use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const PER_PAGE: usize = 10;

#[derive(Clone, Debug)]
pub struct SiteEdition {
    pub id: i64,
    pub day: NaiveDate,
    pub number: i64,
    pub letter: &'static str,
    pub pages: Vec<String>,
}

// The real archive starts decades ago, so its search is never empty.
fn oldest_edition() -> SiteEdition {
    SiteEdition {
        id: 1,
        day: NaiveDate::from_ymd_opt(1992, 1, 2).expect("a day"),
        number: 1,
        letter: "",
        pages: vec![],
    }
}

pub struct GazetteSite {
    site: Arc<Site>,
    server: JoinHandle<()>,
}

struct Site {
    base_url: String,
    editions: Mutex<Vec<SiteEdition>>,
    queries: Mutex<Vec<String>>,
    stalled: AtomicBool,
}

impl GazetteSite {
    pub async fn start(mut editions: Vec<SiteEdition>) -> GazetteSite {
        editions.push(oldest_edition());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake gazette site");
        let address = listener.local_addr().expect("fake gazette site address");
        let site = Arc::new(Site {
            base_url: format!("http://{address}"),
            editions: Mutex::new(editions),
            queries: Mutex::new(Vec::new()),
            stalled: AtomicBool::new(false),
        });
        let router = Router::new()
            .route("/pesquisa", get(search))
            .route("/pdf/{id}", get(pdf))
            .with_state(Arc::clone(&site));
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve the fake gazette site");
        });
        GazetteSite { site, server }
    }

    pub fn api_url(&self) -> String {
        format!("{}/pesquisa", self.site.base_url)
    }

    pub fn pdf_url(&self, id: i64) -> String {
        self.site.pdf_url(id)
    }

    pub fn publish(&self, edition: SiteEdition) {
        lock(&self.site.editions).push(edition);
    }

    pub fn queries(&self) -> Vec<String> {
        lock(&self.site.queries).clone()
    }

    pub fn stall(&self) {
        self.site.stalled.store(true, Ordering::SeqCst);
    }
}

impl Drop for GazetteSite {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Site {
    fn pdf_url(&self, id: i64) -> String {
        format!("{}/pdf/{id}", self.base_url)
    }

    fn is_stalled(&self) -> bool {
        self.stalled.load(Ordering::SeqCst)
    }
}

async fn search(State(site): State<Arc<Site>>, uri: Uri) -> Response {
    lock(&site.queries).push(uri.query().unwrap_or_default().to_owned());
    if site.is_stalled() {
        return never_ending(b"{").into_response();
    }
    let Query(params) = Query::<HashMap<String, String>>::try_from_uri(&uri).unwrap_or_default();
    if params.get("q").is_none_or(String::is_empty) {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let page = params
        .get("page")
        .and_then(|page| page.parse().ok())
        .unwrap_or(1);
    listing(&site, page).to_string().into_response()
}

fn listing(site: &Site, page: usize) -> Value {
    let mut editions = lock(&site.editions).clone();
    editions.sort_by_key(|edition| Reverse((edition.day, edition.id)));
    let data: Vec<Value> = editions
        .iter()
        .skip((page - 1) * PER_PAGE)
        .take(PER_PAGE)
        .map(|edition| {
            json!({
                "id": edition.id,
                "numero": edition.number,
                "letra": edition.letter,
                "edicao": format!("{}{}", edition.number, edition.letter),
                "data_publicacao": edition.day.to_string(),
                "suplementar": !edition.letter.is_empty(),
                "url": site.pdf_url(edition.id),
            })
        })
        .collect();
    json!({
        "data": data,
        "meta": {"current_page": page, "last_page": editions.len().div_ceil(PER_PAGE)},
    })
}

async fn pdf(State(site): State<Arc<Site>>, Path(id): Path<String>) -> Response {
    if site.is_stalled() {
        return (
            [(header::CONTENT_TYPE, "application/pdf")],
            never_ending(b"%PDF-1.4\n"),
        )
            .into_response();
    }
    let editions = lock(&site.editions);
    let Some(edition) = editions.iter().find(|edition| edition.id.to_string() == id) else {
        return (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    };
    let pages: Vec<&str> = edition.pages.iter().map(String::as_str).collect();
    (
        [(header::CONTENT_TYPE, "application/pdf")],
        super::pdf::pdf(&pages),
    )
        .into_response()
}

fn never_ending(first_chunk: &'static [u8]) -> Body {
    let first = stream::iter([Ok::<_, Infallible>(Bytes::from_static(first_chunk))]);
    Body::from_stream(first.chain(stream::pending()))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
