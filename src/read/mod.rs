use std::{
    cmp::Ordering,
    collections::HashMap,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    body::{Body, Bytes},
    extract::{Path as Route, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, put},
    Json, Router,
};
use epub::doc::{EpubDoc, NavPoint};
use flate2::{write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{
    auth::api_key,
    drop::{authorised, Status},
    library::{
        epub::{decode, first_image, resolve},
        models::{Book, LibraryState},
        progress::{self, Progress},
    },
};

const SHELF: &str = include_str!("shelf.html");
const OFFLINE: &str = include_str!("offline.html");
const MANIFEST: &str = include_str!("manifest.webmanifest");
const WORKER: &str = include_str!("sw.js");
const PWA: &str = include_str!("pwa.js");
const SHELF_JS: &str = include_str!("shelf.js");
const ICON_192: &[u8] = include_bytes!("icon-192.png");
const ICON_512: &[u8] = include_bytes!("icon-512.png");
const ICON_MASKABLE: &[u8] = include_bytes!("icon-maskable-512.png");
const READER: &str = include_str!("reader.html");
const STYLE: &str = include_str!("reader.css");
const SCRIPT: &str = include_str!("reader.js");

const THUMB: (u32, u32) = (149, 223);
const COVER: (u32, u32) = (355, 530);
const MAX_CACHED_BOOKS: usize = 3;
const MAX_CACHED_BYTES: u64 = 96 * 1024 * 1024;
const MAX_CACHED_PARSES: usize = 3;

type CachedArchive = Arc<Mutex<zip::ZipArchive<Cursor<Arc<[u8]>>>>>;

struct CachedBook {
    path: PathBuf,
    size: u64,
    bytes: Arc<[u8]>,
    archive: Option<CachedArchive>,
}

struct CachedStructure {
    path: PathBuf,
    size: u64,
    body: Arc<Structure>,
}

struct CachedIndex {
    path: PathBuf,
    size: u64,
    resources: Arc<HashMap<String, (String, String)>>,
}

struct ShelfPage {
    library: u64,
    progress: u64,
    html: Bytes,
    gzip: Bytes,
}

static BOOKS: Mutex<Vec<CachedBook>> = Mutex::new(Vec::new());
static SHELF_PAGES: Mutex<Option<ShelfPage>> = Mutex::new(None);
static STRUCTURES: Mutex<Vec<CachedStructure>> = Mutex::new(Vec::new());
static INDEXES: Mutex<Vec<CachedIndex>> = Mutex::new(Vec::new());

pub fn create_read_router() -> Router<Arc<Mutex<LibraryState>>> {
    Router::new()
        .route("/", get(shelf))
        .route("/read", get(move || async { Redirect::to("/") }))
        .route("/offline", get(offline))
        .route("/manifest.webmanifest", get(manifest_json))
        .route("/sw.js", get(worker))
        .route("/pwa.js", get(pwa))
        .route("/shelf.js", get(shelf_script))
        .route("/icon-192.png", get(icon_192))
        .route("/icon-512.png", get(icon_512))
        .route("/icon-maskable-512.png", get(icon_maskable))
        .route("/reader.css", get(style))
        .route("/reader.js", get(script))
        .route("/read/{book_id}", get(reader))
        .route("/read/{book_id}/manifest", get(manifest))
        .route("/read/{book_id}/progress", put(write_progress))
        .route("/read/{book_id}/res/{*path}", get(resource))
}

#[derive(Debug, Serialize)]
struct Manifest {
    title: String,
    author: String,
    layout: &'static str,
    version: String,
    chapters: Vec<Chapter>,
    pages: Vec<Page>,
    progress: View,
}

#[derive(Debug, Serialize, Clone)]
struct Chapter {
    href: String,
    label: String,
}

#[derive(Debug, Serialize, Clone)]
struct Page {
    href: String,
    src: String,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
struct View {
    percent: f64,
    chapter: String,
    chapter_percent: f64,
    page: u32,
    status: String,
}

impl From<Option<Progress>> for View {
    fn from(progress: Option<Progress>) -> Self {
        progress
            .map(|progress| Self {
                percent: progress.percent,
                chapter: progress.chapter,
                chapter_percent: progress.chapter_percent,
                page: progress.page,
                status: progress.status,
            })
            .unwrap_or_default()
    }
}

fn version_of(book: &Book) -> String {
    let stamp = book
        .modified
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);

    format!("{:x}-{:x}", book.size, stamp)
}

async fn shelf(
    State(library): State<Arc<Mutex<LibraryState>>>,
    headers: HeaderMap,
    Query(status): Query<Status>,
) -> Response {
    if !authorised(&headers) {
        return Html(crate::drop::login_page(status.status.as_deref())).into_response();
    }

    let (library_path, books, library_version) = {
        let state = library
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        (state.path.clone(), state.books.clone(), state.version)
    };

    let generation = progress::generation();

    if let Some(page) = cached_shelf(library_version, generation) {
        return page.into_response(headers);
    }

    let page = match tokio::task::spawn_blocking(move || {
        build_shelf(&library_path, &books, library_version, generation)
    })
    .await
    {
        Ok(page) => page,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    *SHELF_PAGES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ShelfPage {
        library: page.library,
        progress: page.progress,
        html: page.html.clone(),
        gzip: page.gzip.clone(),
    });

    page.into_response(headers)
}

fn build_shelf(library_path: &str, books: &[Book], library_version: u64, generation: u64) -> ShelfPage {
    let states = progress::snapshot(library_path);

    let active = |state: Option<&Progress>| {
        state.is_some_and(|progress| {
            progress.percent > 0.0
                && progress.status != "Finished"
                && progress.status != "ReadyToRead"
        })
    };

    let reading = states.values().filter(|progress| active(Some(progress))).count();

    let mut order: Vec<(&Book, Option<&Progress>)> = books
        .iter()
        .map(|book| (book, states.get(&book.id.to_string())))
        .collect();
    order.sort_by(|(left, left_state), (right, right_state)| {
        match (active(*left_state), active(*right_state)) {
            (true, true) => {
                let left_stamp = left_state.map(|state| state.updated).unwrap_or_default();
                let right_stamp = right_state.map(|state| state.updated).unwrap_or_default();

                right_stamp
                    .cmp(&left_stamp)
                    .then_with(|| left.title.cmp(&right.title))
            }
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => left.title.cmp(&right.title),
        }
    });

    let mut markup = String::new();
    let key = api_key();

    const READ_ICON: &str = r#"<svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3.2 8.5 6.4 11.7 12.8 4.6"/></svg>"#;
    const UNREAD_ICON: &str = r#"<svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3.5 6.5a4.8 4.8 0 1 1 1 5.2"/><path d="M3.5 3.3v3.2h3.2"/></svg>"#;

    for (book, state) in &order {
        let state = *state;
        let percent = state.map(|state| state.percent).unwrap_or_default();
        let finished = state.is_some_and(|progress| {
            progress.status != "ReadyToRead"
                && (progress.status == "Finished" || progress.percent >= 99.5)
        });
        let in_progress = !finished && active(state);
        let cover = format!(
            "/{key}/{}/{}/{}/false/image.jpg",
            book.id, THUMB.0, THUMB.1
        );
        let crisp = format!(
            "/{key}/{}/{}/{}/false/image.jpg",
            book.id, COVER.0, COVER.1
        );

        let meter = if finished {
            r#"<progress max="100" value="100.0"></progress><span>Finished</span>"#.to_string()
        } else if in_progress {
            format!(
                r#"<progress max="100" value="{percent:.1}"></progress><span>{percent:.0}%</span>"#
            )
        } else {
            String::new()
        };

        let actions = if in_progress {
            format!(
                r#"<div class="cover-actions"><button class="cover-action" type="button" data-action="read" aria-label="Mark as read" title="Mark as read">{READ_ICON}</button><button class="cover-action" type="button" data-action="unread" aria-label="Mark as unread" title="Mark as unread">{UNREAD_ICON}</button></div>"#
            )
        } else if finished {
            format!(
                r#"<div class="cover-actions"><button class="cover-action" type="button" data-action="unread" aria-label="Mark as unread" title="Mark as unread">{UNREAD_ICON}</button></div>"#
            )
        } else {
            String::new()
        };

        let series = book
            .series
            .as_ref()
            .map(|series| format!(r#" data-series="{}""#, escape(&series.name)))
            .unwrap_or_default();

        let author = if book.author.trim().is_empty() {
            String::from(r#"<span class="by" aria-hidden="true"></span>"#)
        } else {
            let escaped = escape(&book.author);
            format!(
                r#"<button class="by" type="button" data-author="{escaped}" aria-label="Search books by {escaped}">{escaped}</button>"#
            )
        };

        markup.push_str(&format!(
            r#"<li class="book" data-book="{id}"{series}><div class="cover-box"><div class="cover" data-initials="{initials}"><img src="{cover}" srcset="{cover} 1x, {crisp} 2x" alt="" loading="lazy" decoding="async"></div>{actions}</div><a class="book-link" href="/read/{id}"><span class="name">{title}</span></a>{author}<span class="read-line">{meter}</span></li>"#,
            id = book.id,
            series = series,
            initials = escape(&initials(&book.title)),
            cover = cover,
            crisp = crisp,
            actions = actions,
            title = escape(&book.title),
            author = author,
            meter = meter,
        ));
        markup.push('\n');
    }

    let lede = if reading > 0 {
        format!("{} books · {reading} in progress", books.len())
    } else {
        format!("{} books", books.len())
    };

    let html = Bytes::from(
        SHELF
            .replace("{{COUNT}}", &lede)
            .replace("{{BOOKS}}", &markup)
            .into_bytes(),
    );
    let gzip = Bytes::from(deflate(&html));
    ShelfPage {
        library: library_version,
        progress: generation,
        html,
        gzip,
    }
}

fn cached_shelf(library: u64, progress: u64) -> Option<ShelfPage> {
    let cache = SHELF_PAGES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let page = cache.as_ref()?;

    if page.library != library || page.progress != progress {
        return None;
    }

    Some(ShelfPage {
        library: page.library,
        progress: page.progress,
        html: page.html.clone(),
        gzip: page.gzip.clone(),
    })
}

fn deflate(body: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    let _ = encoder.write_all(body);

    encoder.finish().unwrap_or_default()
}

impl ShelfPage {
    fn into_response(self, headers: HeaderMap) -> Response {
        let accepted = headers
            .get(header::ACCEPT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("gzip"));

        let body = if accepted {
            Body::from(self.gzip)
        } else {
            Body::from(self.html)
        };
        let mut response = Response::new(body);
        let head = response.headers_mut();

        head.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        head.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        head.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));

        if accepted {
            head.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }

        response
    }
}

async fn reader(
    State(library): State<Arc<Mutex<LibraryState>>>,
    headers: HeaderMap,
    Route(book_id): Route<String>,
) -> Response {
    if !authorised(&headers) {
        return Redirect::to("/").into_response();
    }

    let book = {
        let state = library
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        state.find_book_by_id(&book_id).cloned()
    };

    let Some(book) = book else {
        return StatusCode::NOT_FOUND.into_response();
    };

    Html(
        READER
            .replace("{{TITLE}}", &escape(&book.title))
            .replace("{{ID}}", &book.id.to_string()),
    )
    .into_response()
}

async fn manifest(
    State(library): State<Arc<Mutex<LibraryState>>>,
    headers: HeaderMap,
    Route(book_id): Route<String>,
) -> Response {
    if !authorised(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let (book, library_path) = {
        let state = library
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        (state.find_book_by_id(&book_id).cloned(), state.path.clone())
    };

    let Some(book) = book else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let path = book.path.clone();
    let fixed = book.fixed_layout;
    let version = version_of(&book);
    let structure = match tokio::task::spawn_blocking(move || structure_for(&path, fixed)).await {
        Ok(Some(structure)) => structure,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            warn!("cannot read {}: {error}", book.path.display());
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let store = library_path.clone();
    let id = book_id.clone();
    let view = tokio::task::spawn_blocking(move || View::from(progress::load(&store, &id)))
        .await
        .unwrap_or_default();

    let mut response = Json(Manifest {
        title: book.title.clone(),
        author: book.author.clone(),
        layout: if fixed { "fixed" } else { "flow" },
        version,
        chapters: structure.chapters.clone(),
        pages: structure.pages.clone(),
        progress: view,
    })
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

    response
}

async fn write_progress(
    State(library): State<Arc<Mutex<LibraryState>>>,
    headers: HeaderMap,
    Route(book_id): Route<String>,
    Json(view): Json<View>,
) -> Response {
    if !authorised(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let (found, library_path) = {
        let state = library
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        (
            state.find_book_by_id(&book_id).is_some(),
            state.path.clone(),
        )
    };

    if !found {
        return StatusCode::NOT_FOUND.into_response();
    }

    let wanted_id = book_id.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let incoming = Progress {
            percent: view.percent.clamp(0.0, 100.0),
            chapter: view.chapter,
            chapter_percent: view.chapter_percent.clamp(0.0, 100.0),
            page: view.page,
            status: if view.status.is_empty() {
                "Reading".to_string()
            } else {
                view.status
            },
            ..Default::default()
        };

        progress::update(&library_path, &wanted_id, |stored| {
            progress::merge(stored, incoming)
        })
        .map(|_| ())
    })
    .await;

    match stored {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => {
            warn!("cannot store the progress of {book_id}: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            warn!("cannot store the progress of {book_id}: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn resource(
    State(library): State<Arc<Mutex<LibraryState>>>,
    headers: HeaderMap,
    uri: Uri,
    Route((book_id, path)): Route<(String, String)>,
) -> Response {
    if !authorised(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let book = {
        let state = library
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        state.find_book_by_id(&book_id).cloned()
    };

    let Some(book) = book else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let wanted = decode(path.trim_start_matches('/'));

    if wanted.is_empty() || wanted.contains("..") || wanted.starts_with('/') {
        return StatusCode::NOT_FOUND.into_response();
    }

    let served = book.path.clone();
    let opened = tokio::task::spawn_blocking(move || open_resource(&served, &wanted)).await;

    match opened {
        Ok(Some((bytes, mime))) => {
            let mut response = Response::new(Body::from(bytes));
            let mime = HeaderValue::try_from(mime).unwrap_or(HeaderValue::from_static(OCTET));
            response.headers_mut().insert(header::CONTENT_TYPE, mime);
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(if versioned(&uri) {
                    "private, max-age=31536000, immutable"
                } else {
                    "private, max-age=600"
                }),
            );

            response
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            warn!("cannot serve a file of {}: {error}", book.path.display());
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

const OCTET: &str = "application/octet-stream";

async fn offline() -> Response {
    asset(OFFLINE.as_bytes(), "text/html; charset=utf-8", false)
}

async fn manifest_json() -> Response {
    asset(MANIFEST.as_bytes(), "application/manifest+json", false)
}

async fn worker() -> Response {
    asset(WORKER.as_bytes(), "text/javascript; charset=utf-8", false)
}

async fn pwa() -> Response {
    asset(PWA.as_bytes(), "text/javascript; charset=utf-8", false)
}

async fn shelf_script(uri: Uri) -> Response {
    asset(
        SHELF_JS.as_bytes(),
        "text/javascript; charset=utf-8",
        versioned(&uri),
    )
}

async fn icon_192() -> Response {
    icon(ICON_192)
}

async fn icon_512() -> Response {
    icon(ICON_512)
}

async fn icon_maskable() -> Response {
    icon(ICON_MASKABLE)
}

fn icon(bytes: &'static [u8]) -> Response {
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );

    response
}

async fn style(uri: Uri) -> Response {
    asset(STYLE.as_bytes(), "text/css; charset=utf-8", versioned(&uri))
}

async fn script(uri: Uri) -> Response {
    asset(
        SCRIPT.as_bytes(),
        "text/javascript; charset=utf-8",
        versioned(&uri),
    )
}

fn versioned(uri: &Uri) -> bool {
    uri.query()
        .is_some_and(|query| query.split('&').any(|pair| pair.starts_with("v=")))
}

fn asset(bytes: &'static [u8], mime: &'static str, immutable: bool) -> Response {
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    headers.insert(
        header::CACHE_CONTROL,
        if immutable {
            HeaderValue::from_static("public, max-age=31536000, immutable")
        } else {
            HeaderValue::from_static("no-cache")
        },
    );

    response
}

struct Structure {
    chapters: Vec<Chapter>,
    pages: Vec<Page>,
}

fn structure_for(path: &Path, fixed: bool) -> Option<Arc<Structure>> {
    let size = std::fs::metadata(path).ok()?.len();

    {
        let mut cache = STRUCTURES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(at) = cache
            .iter()
            .position(|cached| cached.path == path && cached.size == size)
        {
            let entry = cache.remove(at);
            let body = entry.body.clone();
            cache.push(entry);

            return Some(body);
        }
    }

    let body = Arc::new(structure_of(path, size, fixed)?);
    let mut cache = STRUCTURES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(at) = cache
        .iter()
        .position(|cached| cached.path == path && cached.size == size)
    {
        let entry = cache.remove(at);
        let existing = entry.body.clone();
        cache.push(entry);
        return Some(existing);
    }

    while cache.len() >= MAX_CACHED_PARSES {
        cache.remove(0);
    }

    cache.push(CachedStructure {
        path: path.to_path_buf(),
        size,
        body: body.clone(),
    });

    Some(body)
}

fn structure_of(path: &Path, size: u64, fixed: bool) -> Option<Structure> {
    let mut doc = EpubDoc::new(path).ok()?;
    store_index(path, size, build_index(&doc.resources));
    let mut labels: HashMap<String, String> = HashMap::new();
    index_toc(&doc.toc, &mut labels);

    if labels.is_empty() {
        if let Some((nav, html)) = nav_document(&mut doc) {
            for (href, label) in nav_points(&html) {
                labels.entry(resolve(&nav, &href)).or_insert(label);
            }
        }
    }

    let mut chapters = Vec::new();

    for item in &doc.spine {
        if !item.linear {
            continue;
        }

        let Some(resource) = doc.resources.get(&item.idref) else {
            continue;
        };
        let href = resource.path.to_string_lossy().replace('\\', "/");
        let label = labels.get(&href).cloned().unwrap_or_default();

        chapters.push(Chapter { href, label });
    }

    let mut pages = Vec::new();

    if fixed {
        for chapter in &chapters {
            let Some(page) = doc.get_resource_str_by_path(&chapter.href) else {
                continue;
            };
            let Some(src) = first_image(&page) else {
                continue;
            };

            pages.push(Page {
                href: chapter.href.clone(),
                src: resolve(&chapter.href, &src),
            });
        }
    }

    Some(Structure { chapters, pages })
}

fn index_toc(points: &[NavPoint], labels: &mut HashMap<String, String>) {
    for point in points {
        let href = point.content.to_string_lossy().replace('\\', "/");
        let href = decode(href.split('#').next().unwrap_or_default());
        let label = point.label.trim();

        if !label.is_empty() {
            labels.entry(href).or_insert_with(|| label.to_string());
        }

        index_toc(&point.children, labels);
    }
}

fn nav_document<R: std::io::Read + std::io::Seek>(doc: &mut EpubDoc<R>) -> Option<(String, String)> {
    let path = doc
        .resources
        .values()
        .find(|resource| {
            resource
                .properties
                .as_deref()
                .is_some_and(|properties| properties.split_whitespace().any(|token| token == "nav"))
        })
        .or_else(|| {
            doc.resources.values().find(|resource| {
                let name = resource.path.to_string_lossy();

                name.ends_with("nav.xhtml") || name.ends_with("toc.xhtml")
            })
        })
        .map(|resource| resource.path.to_string_lossy().replace('\\', "/"))?;

    let html = doc.get_resource_str_by_path(&path)?;

    Some((path, html))
}

fn nav_points(html: &str) -> Vec<(String, String)> {
    let mut points = Vec::new();
    let mut rest = html;

    while let Some(at) = rest.find("<a ") {
        rest = &rest[at..];

        let Some(href_at) = rest.find("href=") else {
            break;
        };
        let quote = rest[href_at + 5..].chars().next().unwrap_or('"');
        let start = href_at + 6;

        let (Some(end), Some(text_at)) = (rest[start..].find(quote), rest.find('>')) else {
            break;
        };

        let href = decode(&rest[start..start + end]);
        let Some(close) = rest[text_at..].find("</a>") else {
            break;
        };
        let label = strip_tags(&rest[text_at + 1..text_at + close]);

        if !href.is_empty() {
            points.push((href, label));
        }

        rest = &rest[text_at + close + 4..];
    }

    points
}

fn strip_tags(html: &str) -> String {
    let mut text = String::new();
    let mut inside = false;

    for character in html.chars() {
        match character {
            '<' => inside = true,
            '>' => inside = false,
            other if !inside => text.push(other),
            _ => {}
        }
    }

    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn initials(title: &str) -> String {
    title
        .split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .take(2)
        .filter_map(|word| word.chars().next())
        .flat_map(char::to_uppercase)
        .collect()
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn cached_book(path: &Path, size: u64) -> Option<(Arc<[u8]>, Option<CachedArchive>)> {
    {
        let mut cache = BOOKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(at) = cache
            .iter()
            .position(|cached| cached.path == path && cached.size == size)
        {
            let entry = cache.remove(at);
            let hit = (entry.bytes.clone(), entry.archive.clone());
            cache.push(entry);

            return Some(hit);
        }
    }

    if size > MAX_CACHED_BYTES {
        let bytes: Arc<[u8]> = Arc::from(std::fs::read(path).ok()?);
        return Some((bytes, None));
    }

    let bytes: Arc<[u8]> = Arc::from(std::fs::read(path).ok()?);
    let archive = zip::ZipArchive::new(Cursor::new(bytes.clone()))
        .ok()
        .map(|archive| Arc::new(Mutex::new(archive)));

    let mut cache = BOOKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(at) = cache
        .iter()
        .position(|cached| cached.path == path && cached.size == size)
    {
        let entry = cache.remove(at);
        let hit = (entry.bytes.clone(), entry.archive.clone());
        cache.push(entry);
        return Some(hit);
    }

    while cache.len() >= MAX_CACHED_BOOKS {
        cache.remove(0);
    }

    cache.push(CachedBook {
        path: path.to_path_buf(),
        size,
        bytes: bytes.clone(),
        archive: archive.clone(),
    });

    Some((bytes, archive))
}

fn open_resource(path: &Path, wanted: &str) -> Option<(Vec<u8>, String)> {
    let size = std::fs::metadata(path).ok()?.len();
    let resources = resources_for(path, size)?;
    let (name, mime) = resources.get(wanted)?;

    if let Some(content) = read_entry(path, size, name) {
        return Some((content, mime.clone()));
    }

    let (bytes, _) = cached_book(path, size)?;

    read_with_epub(&bytes, wanted)
}

fn resources_for(path: &Path, size: u64) -> Option<Arc<HashMap<String, (String, String)>>> {

    {
        let mut cache = INDEXES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(at) = cache
            .iter()
            .position(|cached| cached.path == path && cached.size == size)
        {
            let entry = cache.remove(at);
            let resources = entry.resources.clone();
            cache.push(entry);

            return Some(resources);
        }
    }

    let doc = EpubDoc::new(path).ok()?;
    let resources = build_index(&doc.resources);
    store_index(path, size, resources.clone());

    Some(resources)
}

fn build_index(
    items: &HashMap<String, epub::doc::ResourceItem>,
) -> Arc<HashMap<String, (String, String)>> {
    let mut resources: HashMap<String, (String, String)> = HashMap::new();

    for resource in items.values() {
        let name = resource.path.to_string_lossy().replace('\\', "/");
        let entry = (
            resource.path.to_string_lossy().into_owned(),
            resource.mime.clone(),
        );
        let decoded = decode(&name);

        if decoded != name {
            resources.insert(decoded, entry.clone());
        }

        resources.insert(name, entry);
    }

    Arc::new(resources)
}

fn store_index(path: &Path, size: u64, resources: Arc<HashMap<String, (String, String)>>) {
    let mut cache = INDEXES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(at) = cache
        .iter()
        .position(|cached| cached.path == path && cached.size == size)
    {
        cache.remove(at);
    }

    while cache.len() >= MAX_CACHED_PARSES {
        cache.remove(0);
    }

    cache.push(CachedIndex {
        path: path.to_path_buf(),
        size,
        resources,
    });
}

fn read_entry(path: &Path, size: u64, name: &str) -> Option<Vec<u8>> {
    if size > MAX_CACHED_BYTES {
        let mut archive = zip::ZipArchive::new(std::fs::File::open(path).ok()?).ok()?;

        return content_of(&mut archive, name);
    }

    let (_, archive) = cached_book(path, size)?;
    let archive = archive?;
    let mut guard = archive
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    content_of(&mut guard, name)
}

fn content_of<R: std::io::Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
) -> Option<Vec<u8>> {
    let mut file = archive.by_name(name).ok()?;
    let mut content = Vec::with_capacity(file.size() as usize);

    std::io::Read::read_to_end(&mut file, &mut content).ok()?;

    Some(content)
}

fn read_with_epub(bytes: &[u8], wanted: &str) -> Option<(Vec<u8>, String)> {
    let mut doc = EpubDoc::from_reader(Cursor::new(bytes)).ok()?;

    let resource = doc.resources.values().find(|resource| {
        let path = resource.path.to_string_lossy().replace('\\', "/");

        path == wanted || decode(&path) == wanted
    })?;
    let mime = resource.mime.clone();
    let path = resource.path.clone();
    let content = doc
        .get_resource_by_path(&path)
        .or_else(|| doc.get_resource_by_path(decode(&path.to_string_lossy())))?;

    Some((content, mime))
}
