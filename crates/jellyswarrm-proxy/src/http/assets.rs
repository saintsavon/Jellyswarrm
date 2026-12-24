//! Serve embedded web assets and the root index, preserving exact `/web` lookup semantics.
use crate::servers::ServerStorageService;
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use percent_encoding::percent_decode_str;
use rust_embed::RustEmbed;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, LazyLock},
};
use tracing::{debug, error, warn};
#[derive(RustEmbed)]
#[folder = "static/"]
pub(crate) struct Asset;

/// Version metadata belonging to the embedded Jellyfin web assets.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct JellyfinUiVersion {
    pub(crate) version: String,
    pub(crate) commit: String,
}
impl Default for JellyfinUiVersion {
    fn default() -> Self {
        Self {
            version: "unknown".into(),
            commit: "unknown".into(),
        }
    }
}
fn embedded_version() -> Option<JellyfinUiVersion> {
    let Some(file) = Asset::get("ui-version.env") else {
        tracing::error!("Failed to load Jellyfin UI version info from embedded resources");
        return None;
    };
    let content = String::from_utf8_lossy(&file.data);
    let mut result = JellyfinUiVersion::default();
    for line in content.lines() {
        if let Some(version) = line.strip_prefix("UI_VERSION=") {
            result.version = version.into();
        } else if let Some(commit) = line.strip_prefix("UI_COMMIT=") {
            result.commit = commit.into();
        }
    }
    Some(result)
}
pub(crate) static JELLYFIN_UI_VERSION: LazyLock<Option<JellyfinUiVersion>> =
    LazyLock::new(embedded_version);

type CustomAssets = HashMap<&'static str, Bytes>;

pub(super) static CUSTOM_ASSETS: LazyLock<CustomAssets> = LazyLock::new(|| {
    let Some(dir) = std::env::var_os("JELLYSWARRM_WEB_CUSTOM_DIR") else {
        return CustomAssets::new();
    };
    let dir = Path::new(&dir);
    if !dir.is_absolute() || !dir.is_dir() {
        warn!(
            "JELLYSWARRM_WEB_CUSTOM_DIR must be an absolute directory; web customization disabled"
        );
        return CustomAssets::new();
    }
    let Some(index) = Asset::get("index.html") else {
        warn!("Cannot customize web client: missing embedded index.html");
        return CustomAssets::new();
    };
    custom_assets(dir, &String::from_utf8_lossy(&index.data))
});

fn custom_assets(dir: &Path, html: &str) -> CustomAssets {
    let mut assets = CustomAssets::new();
    let Some(end) = html.find("</head>") else {
        warn!("Cannot customize web client: missing </head>");
        return assets;
    };
    let mut tags = String::new();
    for (name, tag) in [
        ("custom.css", r#"<link rel="stylesheet" href="custom.css">"#),
        ("custom.js", r#"<script defer src="custom.js"></script>"#),
    ] {
        let path = dir.join(name);
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            _ => {
                warn!("Skipping inaccessible or non-regular {name}");
                continue;
            }
        }
        match std::fs::read(path) {
            Ok(data) if !data.is_empty() => {
                assets.insert(name, Bytes::from(data));
                tags.push_str(tag);
            }
            Ok(_) => (),
            Err(e) => warn!("Cannot read {name}: {e}"),
        }
    }
    if !assets.is_empty() {
        let mut index = html.to_owned();
        index.insert_str(end, &tags);
        assets.insert("index.html", Bytes::from(index));
    }
    assets
}

fn custom_response(name: &str) -> Option<Response<Body>> {
    let bytes = CUSTOM_ASSETS.get(name)?;
    let mime = mime_guess::from_path(name).first_or_octet_stream();
    Some(
        Response::builder()
            .header("Content-Type", mime.as_ref())
            .header("Cache-Control", "no-store")
            .body(Body::from(bytes.clone()))
            .expect("static web asset headers are valid"),
    )
}

pub(super) async fn index_handler(
    State(state): State<Arc<ServerStorageService>>,
    _req: Request,
) -> Result<Response<Body>, StatusCode> {
    let servers = state.list_servers().await.map_err(|e| {
        error!("Failed to list servers: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    if servers.is_empty() {
        // No servers configured, redirect to UI management
        Ok(Response::builder()
            .status(StatusCode::TEMPORARY_REDIRECT)
            .header("Location", "/ui")
            .body(Body::empty())
            .map_err(|e| {
                error!("Failed to build redirect response: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })?)
    } else {
        // Servers exist, return the index.html page
        if let Some(response) = custom_response("index.html") {
            return Ok(response);
        }
        if let Some(content) = Asset::get("index.html") {
            Ok(Response::builder()
                .header("Content-Type", "text/html")
                .body(Body::from(content.data.into_owned()))
                .map_err(|e| {
                    error!("Failed to build index response: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                })?)
        } else {
            // Fallback if index.html is not found in assets
            error!("index.html not found in static assets");
            Err(StatusCode::NOT_FOUND)
        }
    }
}

/// Map a request path to the embedded asset key. Clients like the official WebOS
/// app load the UI from `<server>/web/index.html`, but the dist is embedded with
/// root-relative keys, so strip the `/web/` prefix (and map bare `/web` to
/// `index.html`). Unprefixed paths pass through unchanged.
fn normalize_asset_lookup_path(path: &str) -> String {
    if path == "web" || path == "web/" {
        // Bare /web (or /web/) serves the UI entry point just like /.
        return "index.html".to_string();
    }

    match path.strip_prefix("web/") {
        Some(rest) => {
            if rest.is_empty() {
                "index.html".to_string()
            } else {
                rest.to_string()
            }
        }
        None => path.to_string(),
    }
}

pub(super) fn serve(req: &Request) -> Option<Result<Response<Body>, StatusCode>> {
    // check if a resource was requested
    let path = req.uri().path();
    debug!("Using generic processing for path: {}", path);
    let path = if let Some(path) = path.strip_prefix('/') {
        path
    } else {
        path
    };
    let path = if path.is_empty() { "index.html" } else { path };
    let decoded_path = normalize_asset_lookup_path(&percent_decode_str(path).decode_utf8_lossy());
    if let Some(response) = custom_response(&decoded_path) {
        return Some(Ok(response));
    }
    if let Some(content) = Asset::get(&decoded_path) {
        let mime = mime_guess::from_path(&decoded_path).first_or_octet_stream();
        return Some(
            Response::builder()
                .header("Content-Type", mime.as_ref())
                .body(Body::from(content.data.into_owned()))
                .map_err(|e| {
                    error!("Failed to build static asset response: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                }),
        );
    }

    None
}

#[cfg(test)]
mod web_asset_path_tests {
    use super::{custom_assets, normalize_asset_lookup_path};

    #[test]
    fn custom_web_files_are_optional_and_only_linked_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let html = "<head></head><body></body>";
        std::fs::write(root.join("private.txt"), "private").unwrap();
        assert!(custom_assets(root, html).is_empty());

        for (js, css) in [(true, false), (false, true), (true, true)] {
            for (name, enabled) in [("custom.js", js), ("custom.css", css)] {
                std::fs::write(root.join(name), if enabled { name } else { "" }).unwrap();
            }
            let assets = custom_assets(root, html);
            let index = std::str::from_utf8(&assets["index.html"]).unwrap();
            assert_eq!(assets.len(), 1 + usize::from(js) + usize::from(css));
            assert_eq!(index.matches("custom.js").count(), usize::from(js));
            assert_eq!(index.matches("custom.css").count(), usize::from(css));
            assert!(index.ends_with("</head><body></body>"));
            for name in assets.keys().filter(|name| **name != "index.html") {
                assert_eq!(assets[*name], name.as_bytes());
            }
        }
        assert!(custom_assets(root, "<body></body>").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn custom_web_files_do_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("private.txt"), "private").unwrap();
        std::os::unix::fs::symlink("private.txt", root.join("custom.js")).unwrap();
        std::fs::create_dir(root.join("custom.css")).unwrap();
        assert!(custom_assets(root, "<head></head>").is_empty());
    }

    #[test]
    fn keeps_root_level_paths_unchanged() {
        assert_eq!(normalize_asset_lookup_path("index.html"), "index.html");
        assert_eq!(
            normalize_asset_lookup_path("main.jellyfin.bundle.js"),
            "main.jellyfin.bundle.js"
        );
        assert_eq!(
            normalize_asset_lookup_path("fonts/noto-sans-latin-400-normal.woff2"),
            "fonts/noto-sans-latin-400-normal.woff2"
        );
    }

    #[test]
    fn maps_web_root_to_index_html() {
        assert_eq!(normalize_asset_lookup_path("web"), "index.html");
        assert_eq!(normalize_asset_lookup_path("web/"), "index.html");
    }

    #[test]
    fn strips_web_prefix_for_embedded_assets() {
        assert_eq!(normalize_asset_lookup_path("web/index.html"), "index.html");
        assert_eq!(
            normalize_asset_lookup_path("web/manifest.json"),
            "manifest.json"
        );
        // Query strings never reach this function (path only), but hashed names must
        // survive the strip.
        assert_eq!(
            normalize_asset_lookup_path(
                "web/fonts/noto-sans-latin-400-normal.f5cd7b617bcb047bfaa4.woff2"
            ),
            "fonts/noto-sans-latin-400-normal.f5cd7b617bcb047bfaa4.woff2"
        );
    }

    #[test]
    fn does_not_strip_when_prefix_is_not_exactly_web_slash() {
        // "webfonts" starts with "web" but not with the "web/" directory prefix.
        assert_eq!(
            normalize_asset_lookup_path("webfonts/some-font.ttf"),
            "webfonts/some-font.ttf"
        );
        // Upstream API paths are untouched and keep falling through to proxying.
        assert_eq!(
            normalize_asset_lookup_path("Users/abc/Items"),
            "Users/abc/Items"
        );
    }
}
