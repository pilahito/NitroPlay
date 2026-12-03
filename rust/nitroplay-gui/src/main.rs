//! NitroPlay (Windows): interfaz con temas/marcos reales, cuenta PSN, deteccion/WAKEUP,
//! sesion de juego remoto en Rust puro (`session.rs`), actualizador GitHub (`updater.rs`) y guia HDR.
//! El login de Sony va dentro de la ventana: se corta la redireccion, se saca el `code`
//! y se calcula el Account-ID. Todo en Rust (wry + tao).
#![windows_subsystem = "windows"]

#[cfg(windows)]
mod stream_window;
#[cfg(windows)]
mod video_decoder;
mod stream_audio;
mod stream_ping;
mod input_profiles;

use nitroplay_core::discovery::{
    scan_lan_with_targets, user_credential_from_regist_key, wakeup, ConsoleState, Generation,
};
use nitroplay_core::net::UreqHttp;
use nitroplay_core::pack::{
    export_pack_zip_with_fondos, import_folder, import_zip, import_zip_optional, scan_themes_dir,
    slug_id_from_filename, valid_pack_id, zip_root_image_names, ImportReport, InstalledTheme,
};
use nitroplay_core::regist::{register, RegistError, RegistRequest};
use nitroplay_core::regist_payload::base64_encode;
use nitroplay_core::session::{
    ConsoleBackend, NitroPlaySession, PlayStationBackend, SessionConfig, SessionEvent, VideoCodec,
    VideoProfile,
};
use nitroplay_core::takion::{ControllerHandle, StreamEvent, TakionStreamSession};
use nitroplay_core::updater::{
    check as check_updates, download_asset, fetch_checksums, windows_update_script, Platform,
    Release,
};
use nitroplay_core::wallpapers::{
    download_theme_wallpaper, existing_theme_wallpaper, fetch_cached, is_image, list_local,
    provider_by_id, theme_by_id, theme_wallpaper_needs_upgrade, ProviderError, Target,
    WallpaperItem, THEME_CATALOG,
};
use psn_account::{
    account_id_base64, basic_auth_header, code_from_redirect_url, login_url, parse_access_token,
    parse_user_id, token_body, REDIRECT_URI, TOKEN_URL,
};
use serde_json::json;
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};
use tao::{
    event::{DeviceEvent, Event, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::{Fullscreen, Icon, WindowBuilder},
};
use wry::WebViewBuilder;

const UI: &str = include_str!("ui.html");
const DEFAULT_THEMES_ZIP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/default-themes.zip"));
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

enum UiEvent {
    Login,
    Bg(String),
    Consoles(String),
    Code(String),
    Done(Result<String, String>),
    Reg(Result<String, String>),
    Wakeup(String, Result<(String, String, String), String>),
    SessionUpdate(String),
    UpdateCheck(String),
    UpdateProgress(u64, u64),
    UpdateDownloaded(Result<String, String>),
    QuitForUpdate,
    Fs,
    Packs(String),
    PackImg(String),
    Imported(Result<String, String>),
    LocalWps(String),
    WpThumb(usize, String),
    WpSearch(String),
    OnlineBg(Result<String, String>),
    LocalBg(Result<String, String>),
    ThemeCatalog(String),
    ThemeWp(String, String),
    ThemeWpErr(String, String),
    ThemeDlStatus(String),
    OpenStreamWindow {
        width: u32,
        height: u32,
        title: String,
        sharpness: f32,
    },
    StreamVideoFrame(video_decoder::Nv12Frame),
    StreamStats(stream_window::StreamStats),
    RefreshStreamFrame,
    FocusStreamWindow,
    ShowMainWindow,
    InputProfilesChanged(String, bool),
    ToggleStreamFullscreen,
    ToggleStreamFrame,
    CloseStreamWindow,
}

/// Solo "none" es integrado: todos los marcos visuales son PNG reales de `marcos/<id>/frame.png` o packs `.zip`.
const BUILTIN_FRAMES: [&str; 1] = ["none"];

fn valid_frame(id: &str) -> bool {
    BUILTIN_FRAMES.contains(&id)
        || id
            .strip_prefix("u-")
            .map(valid_pack_id)
            .unwrap_or(false)
}

/// Raiz del proyecto en disco (`D:\Proyectos\nitroplay-rust`), si existe en este equipo.
fn project_root() -> Option<PathBuf> {
    let manifest_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf);
    if let Some(root) = manifest_root.filter(|p| p.join("rust").join("Cargo.toml").is_file()) {
        return Some(root);
    }
    for start in [std::env::current_dir().ok(), std::env::current_exe().ok()]
        .into_iter()
        .flatten()
    {
        for anc in start.ancestors() {
            if anc.join("rust").join("Cargo.toml").is_file() {
                return Some(anc.to_path_buf());
            }
        }
    }
    None
}

/// Carpeta de datos de NitroPlay: `<proyecto>\nitroplay-data` (en el mismo disco del proyecto) o `%APPDATA%\NitroPlay`.
fn nitro_dir() -> Option<PathBuf> {
    let dir = project_root()
        .map(|r| r.join("nitroplay-data"))
        .or_else(|| std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("NitroPlay")))?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Packs importados: `<nitro_dir>\temas\<id>\{theme.json, frame.png, wallpaper.*}`
fn packs_dir() -> Option<PathBuf> {
    let dir = nitro_dir()?.join("temas");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Carpeta de fondos y temas HD: `rust/nitroplay-gui/assets/fondos` en el repositorio, o `<nitro_dir>\fondos`.
fn wallpapers_dir() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = if project_root().is_some() && manifest_dir.join("Cargo.toml").is_file() {
        manifest_dir.join("assets").join("fondos")
    } else {
        nitro_dir()?.join("fondos")
    };
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn appdata_wallpapers_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("NitroPlay").join("fondos"))
}

fn updates_dir() -> PathBuf {
    nitro_dir()
        .map(|d| d.join("updates"))
        .unwrap_or_else(|| std::env::temp_dir().join("NitroPlay-update"))
}

/// Cache de fondos descargados: `<nitro_dir>\wallpapers\cache`
fn wallpapers_cache_dir() -> Option<PathBuf> {
    let dir = nitro_dir()?.join("wallpapers").join("cache");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Carpeta vinculada por el usuario (ej. `C:\Users\David\Downloads\temas`), si existe.
fn linked_themes_dir() -> Option<PathBuf> {
    get_key("themes-dir")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

/// Sugerencia inicial para el selector de carpeta si existe `Downloads\temas`.
fn default_downloads_temas() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE")?;
    let p = PathBuf::from(home).join("Downloads").join("temas");
    p.is_dir().then_some(p)
}

/// Reune todos los temas/marcos disponibles desde `%APPDATA%\NitroPlay\temas` y la carpeta vinculada (ignorando `originales/`).
fn collect_themes() -> Vec<InstalledTheme> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(dir) = packs_dir() {
        for t in scan_themes_dir(&dir) {
            if seen.insert(t.meta.id.clone()) {
                out.push(t);
            }
        }
    }
    if let Some(dir) = linked_themes_dir() {
        for t in scan_themes_dir(&dir) {
            if out.len() >= 120 {
                break;
            }
            if seen.insert(t.meta.id.clone()) {
                out.push(t);
            }
        }
    }
    out
}

/// Imagen de un marco (max 16 MB, PNG/JPEG/WebP) como argumentos JS `"id","data:image/...;base64,..."`.
fn pack_image_args(frame_id: &str) -> Option<String> {
    let id = frame_id.strip_prefix("u-")?;
    if !valid_pack_id(id) {
        return None;
    }
    let theme = collect_themes().into_iter().find(|t| t.meta.id == id)?;
    let bytes = std::fs::read(&theme.frame_path).ok()?;
    if bytes.len() > 16_000_000 {
        return None;
    }
    let data_url = image_data_url_from_bytes(&bytes)?;
    let id_json = serde_json::to_string(frame_id).ok()?;
    let data_json = serde_json::to_string(&data_url).ok()?;
    Some(format!("{id_json},{data_json}"))
}

/// Lista los marcos disponibles en JSON seguro para la interfaz.
fn scan_packs() -> String {
    let items: Vec<serde_json::Value> = collect_themes()
        .into_iter()
        .map(|t| {
            let accent = t
                .meta
                .accent_rgb
                .map(|c| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]))
                .unwrap_or_default();
            let has_vp = t.meta.viewport.is_some();
            let (vx, vy, vw, vh) = t
                .meta
                .viewport
                .map(|v| (v.x * 100.0, v.y * 100.0, v.w * 100.0, v.h * 100.0))
                .unwrap_or((14.0, 12.0, 72.0, 76.0));
            json!({
                "id": format!("u-{}", t.meta.id),
                "n": t.meta.name,
                "s": t.meta.system,
                "ac": accent,
                "has_vp": has_vp,
                "vx": vx,
                "vy": vy,
                "vw": vw,
                "vh": vh,
            })
        })
        .collect();
    serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
}

fn summarize_report(report: &ImportReport) -> Result<String, String> {
    let mut txt = format!(
        "Marcos nuevos: {}. Fondos en marcos: {}. Fondos en raíz: {}.",
        report.imported.len(),
        report.merged_wallpaper.len(),
        report.imported_wallpapers.len()
    );
    if !report.skipped.is_empty() {
        let motivos: Vec<String> = report
            .skipped
            .iter()
            .map(|(id, m)| format!("{id}: {m}"))
            .collect();
        txt.push_str(&format!(
            " Descartados: {}. {}",
            report.skipped.len(),
            motivos.join("; ")
        ));
    }
    if report.imported.is_empty()
        && report.merged_wallpaper.is_empty()
        && report.imported_wallpapers.is_empty()
    {
        Err(txt)
    } else {
        Ok(txt)
    }
}

/// Abre el selector de destino y exporta marcos y fondos en un `.zip` compatible con `import_zip`.
fn export_pack_zip_dialog() -> Result<String, String> {
    let root = nitro_dir().ok_or("No se encuentra la carpeta de datos de NitroPlay.")?;
    let extra_fondos = wallpapers_dir();
    let has_frames = packs_dir()
        .map(|d| !scan_themes_dir(&d).is_empty())
        .unwrap_or(false);
    let has_wps = !collect_local_wallpapers().is_empty()
        || appdata_wallpapers_dir()
            .map(|d| !list_local(&d).is_empty())
            .unwrap_or(false);
    if !has_frames && !has_wps {
        return Err("Todavía no hay marcos ni fondos descargados para exportar.".into());
    }
    let Some(mut dest) = rfd::FileDialog::new()
        .set_file_name("nitroplay-pack.zip")
        .add_filter("Pack de NitroPlay (.zip)", &["zip"])
        .save_file()
    else {
        return Err("Exportación cancelada.".into());
    };
    if dest.extension().is_none() {
        dest.set_extension("zip");
    }
    let file = std::fs::File::create(&dest).map_err(|e| format!("No se pudo crear el zip: {e}"))?;
    let report = export_pack_zip_with_fondos(&root, extra_fondos.as_deref(), file)?;
    Ok(format!(
        "Pack exportado ({} marcos y {} fondos): {}",
        report.frames,
        report.wallpapers,
        dest.display()
    ))
}

fn theme_http() -> UreqHttp {
    UreqHttp::with_user_agent("NitroPlay/2.0")
}

fn theme_catalog_json() -> String {
    let fondos_dir = wallpapers_dir();
    let items: Vec<serde_json::Value> = THEME_CATALOG
        .iter()
        .map(|t| {
            let downloaded = fondos_dir
                .as_deref()
                .and_then(|d| existing_theme_wallpaper(d, t.id))
                .is_some();
            json!({
                "id": t.id,
                "name": t.name,
                "sub": t.subtitle,
                "platform": t.platform.as_str(),
                "platform_label": t.platform.label(),
                "query": t.query,
                "frame": t.frame_id,
                "bg": t.bg,
                "panel": t.panel,
                "sidebar": t.sidebar,
                "border": t.border,
                "accent": t.accent,
                "fg": t.accent_fg,
                "downloaded": downloaded,
            })
        })
        .collect();
    json!({
        "fondos_dir": fondos_dir.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        "items": items,
    })
    .to_string()
}

fn read_theme_wallpaper_data_url(fondos_dir: &Path, id: &str) -> Option<String> {
    let p = existing_theme_wallpaper(fondos_dir, id)?;
    let bytes = std::fs::read(p).ok()?;
    image_data_url_from_bytes(&bytes)
}

fn spawn_theme_downloads(
    proxy: &tao::event_loop::EventLoopProxy<UiEvent>,
    active_flag: &Arc<AtomicBool>,
    upgrade_existing: bool,
) {
    let Some(fondos_dir) = wallpapers_dir() else {
        return;
    };
    if active_flag
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        let _ = proxy.send_event(UiEvent::ThemeDlStatus(
            "Ya hay una descarga de temas HD en curso...".into(),
        ));
        return;
    }
    let p = proxy.clone();
    let flag = Arc::clone(active_flag);
    std::thread::spawn(move || {
        let missing: Vec<_> = THEME_CATALOG
            .iter()
            .filter(|t| match existing_theme_wallpaper(&fondos_dir, t.id) {
                None => true,
                Some(path) => upgrade_existing && theme_wallpaper_needs_upgrade(&path),
            })
            .collect();
        if missing.is_empty() {
            let _ = p.send_event(UiEvent::ThemeDlStatus(format!(
                "Los {} temas HD ya están guardados en {}.",
                THEME_CATALOG.len(),
                fondos_dir.display()
            )));
            flag.store(false, Ordering::SeqCst);
            return;
        }
        let http = theme_http();
        let total = missing.len();
        let mut ok_count = 0usize;
        let mut err_count = 0usize;
        for (idx, entry) in missing.into_iter().enumerate() {
            if idx > 0 {
                std::thread::sleep(Duration::from_millis(300));
            }
            let _ = p.send_event(UiEvent::ThemeDlStatus(format!(
                "Descargando {}/{total}: {} ({})...",
                idx + 1,
                entry.name,
                entry.platform.label()
            )));
            match download_theme_wallpaper(&http, entry, &fondos_dir) {
                Ok(path) => {
                    ok_count += 1;
                    if let Ok(bytes) = std::fs::read(&path) {
                        if let Some(d) = image_data_url_from_bytes(&bytes) {
                            let _ = p.send_event(UiEvent::ThemeWp(entry.id.to_string(), d));
                        }
                    }
                }
                Err(e) => {
                    err_count += 1;
                    let msg = e.to_string();
                    eprintln!("[temas] Error descargando '{}' ({}): {msg}", entry.name, entry.id);
                    let _ = p.send_event(UiEvent::ThemeWpErr(entry.id.to_string(), msg));
                }
            }
        }
        let _ = p.send_event(UiEvent::LocalWps(local_wallpapers_json()));
        let summary = if err_count == 0 {
            format!(
                "Descargados {ok_count} fondos HD en {}.",
                fondos_dir.display()
            )
        } else {
            format!(
                "Descargados {ok_count}/{total} fondos HD en {} ({err_count} bloqueados o sin respuesta).",
                fondos_dir.display()
            )
        };
        let _ = p.send_event(UiEvent::ThemeDlStatus(summary));
        flag.store(false, Ordering::SeqCst);
    });
}

fn download_single_theme(id: &str, proxy: &tao::event_loop::EventLoopProxy<UiEvent>) {
    let Some(entry) = theme_by_id(id) else {
        return;
    };
    let Some(fondos_dir) = wallpapers_dir() else {
        return;
    };
    let p = proxy.clone();
    std::thread::spawn(move || {
        if let Some(d) = read_theme_wallpaper_data_url(&fondos_dir, entry.id) {
            let _ = p.send_event(UiEvent::ThemeWp(entry.id.to_string(), d));
            if existing_theme_wallpaper(&fondos_dir, entry.id)
                .is_some_and(|path| !theme_wallpaper_needs_upgrade(&path))
            {
                return;
            }
        }
        let _ = p.send_event(UiEvent::ThemeDlStatus(format!(
            "Descargando fondo HD de {}...",
            entry.name
        )));
        let http = theme_http();
        match download_theme_wallpaper(&http, entry, &fondos_dir) {
            Ok(path) => {
                if let Ok(bytes) = std::fs::read(&path) {
                    if let Some(d) = image_data_url_from_bytes(&bytes) {
                        let _ = p.send_event(UiEvent::ThemeWp(entry.id.to_string(), d));
                    }
                }
                let _ = p.send_event(UiEvent::LocalWps(local_wallpapers_json()));
                let _ = p.send_event(UiEvent::ThemeDlStatus(format!(
                    "Fondo HD de {} guardado en {}.",
                    entry.name,
                    fondos_dir.display()
                )));
            }
            Err(e) => {
                let err = e.to_string();
                eprintln!("[temas] Error descargando '{}' ({}): {err}", entry.name, entry.id);
                let _ = p.send_event(UiEvent::ThemeWpErr(entry.id.to_string(), err.clone()));
                let _ = p.send_event(UiEvent::ThemeDlStatus(format!(
                    "No se pudo descargar {}: {err}",
                    entry.name
                )));
            }
        }
    });
}

/// Abre el selector de archivos, instala el pack `.zip` en `%APPDATA%\NitroPlay` y devuelve un resumen.
fn import_pack_zip() -> Result<String, String> {
    let Some(path) = rfd::FileDialog::new()
        .add_filter("Pack de NitroPlay (.zip)", &["zip"])
        .pick_file()
    else {
        return Err("Importación cancelada.".into());
    };
    let root = nitro_dir().ok_or("No se encuentra la carpeta de datos de NitroPlay.")?;
    let file = std::fs::File::open(&path).map_err(|e| format!("No se pudo abrir el zip: {e}"))?;
    let report = import_zip(file, &root)?;
    summarize_report(&report)
}

fn pick_themes_folder() -> Option<PathBuf> {
    let mut dlg = rfd::FileDialog::new();
    if let Some(def) = default_downloads_temas() {
        dlg = dlg.set_directory(def);
    }
    dlg.pick_folder()
}

/// Importa una carpeta local de temas (`marcos/<id>/` + fondos `.jpg`/`.png` en la raiz, ignorando `originales/`).
fn import_themes_dir() -> Result<String, String> {
    let Some(src) = pick_themes_folder() else {
        return Err("Selección de carpeta cancelada.".into());
    };
    let root = nitro_dir().ok_or("No se encuentra la carpeta de datos de NitroPlay.")?;
    let report = import_folder(&src, &root)?;
    summarize_report(&report)
}

/// Vincula una carpeta local de marcos/temas (`temas/`) sin copiar archivos, cargando `marcos/<id>/` y marcos de la raiz al vuelo.
fn link_themes_dir() -> Result<String, String> {
    let Some(src) = pick_themes_folder() else {
        return Err("Selección de carpeta cancelada.".into());
    };
    let frames = scan_themes_dir(&src);
    if frames.is_empty() {
        return Err(
            "No se encontraron marcos en marcos/<id>/ ni en la raíz (originales/ se ignora).".into(),
        );
    }
    set_key("themes-dir", &src.to_string_lossy());
    Ok(format!(
        "Carpeta cargada: {} marco(s) desde {}.",
        frames.len(),
        src.display()
    ))
}

/// Importa imagenes elegidas por el usuario a `%APPDATA%\NitroPlay\fondos` como fondos personalizados.
fn import_custom_wallpapers() -> Result<String, String> {
    let Some(files) = rfd::FileDialog::new()
        .add_filter("Imágenes de fondo", &["jpg", "jpeg", "png", "webp"])
        .pick_files()
    else {
        return Err("Importación de fondos cancelada.".into());
    };
    let dest = wallpapers_dir().ok_or("No se encuentra la carpeta de fondos.")?;
    let mut imported = 0usize;
    let mut skipped = 0usize;
    for path in files {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            skipped += 1;
            continue;
        };
        match std::fs::read(&path) {
            Ok(bytes) if bytes.len() <= 32 * 1024 * 1024 && is_image(&bytes) => {
                if std::fs::write(dest.join(&name), bytes).is_ok() {
                    imported += 1;
                } else {
                    skipped += 1;
                }
            }
            _ => skipped += 1,
        }
    }
    if imported == 0 {
        Err("No se pudo importar ninguna imagen válida.".into())
    } else if skipped > 0 {
        Ok(format!("Fondos importados: {imported}. Descartados: {skipped}."))
    } else {
        Ok(format!("Fondos importados: {imported}."))
    }
}

/// Reune los fondos personalizados desde `%APPDATA%\NitroPlay\fondos`.
fn collect_local_wallpapers() -> Vec<WallpaperItem> {
    let Some(dir) = wallpapers_dir() else {
        return Vec::new();
    };
    list_local(&dir)
}

fn local_wallpapers_json() -> String {
    let items: Vec<serde_json::Value> = collect_local_wallpapers()
        .into_iter()
        .enumerate()
        .map(|(idx, w)| {
            json!({
                "idx": idx,
                "title": w.title,
                "w": w.width,
                "h": w.height,
                "source": w.source,
            })
        })
        .collect();
    serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
}

fn image_data_url_from_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > 32 * 1024 * 1024 || !is_image(bytes) {
        return None;
    }
    let mime = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/jpeg"
    };
    Some(format!("data:{mime};base64,{}", base64_encode(bytes)))
}

fn local_wallpaper_data_url(idx: usize) -> Option<String> {
    let item = collect_local_wallpapers().into_iter().nth(idx)?;
    let bytes = std::fs::read(&item.image_url).ok()?;
    image_data_url_from_bytes(&bytes)
}

fn apply_local_bg_data_url(idx: usize) -> Result<String, String> {
    let item = collect_local_wallpapers()
        .into_iter()
        .nth(idx)
        .ok_or("No se encontró ese fondo local.")?;
    let bytes = std::fs::read(&item.image_url).map_err(|e| format!("No se pudo leer el fondo: {e}"))?;
    image_data_url_from_bytes(&bytes)
        .ok_or_else(|| "El archivo no es una imagen válida o supera 32 MB.".into())
}

fn search_online_wallpapers(provider_id: &str, query: &str) -> String {
    let Some(provider) = provider_by_id(provider_id) else {
        return json!({ "ok": false, "blocked": false, "msg": "Proveedor desconocido." }).to_string();
    };
    let http = UreqHttp::new();
    match provider.search(&http, query, Target::Desktop) {
        Ok(items) => {
            let list: Vec<serde_json::Value> = items
                .into_iter()
                .take(24)
                .map(|i| {
                    json!({
                        "title": i.title,
                        "image_url": i.image_url,
                        "thumb_url": i.thumb_url,
                        "w": i.width,
                        "h": i.height,
                        "page_url": i.page_url,
                        "source": i.source,
                    })
                })
                .collect();
            json!({ "ok": true, "provider": provider_id, "items": list }).to_string()
        }
        Err(ProviderError::Blocked) => json!({
            "ok": false,
            "blocked": true,
            "gallery": provider.gallery_url(),
            "msg": ProviderError::Blocked.to_string(),
        })
        .to_string(),
        Err(e) => json!({ "ok": false, "blocked": false, "msg": e.to_string() }).to_string(),
    }
}

fn fetch_online_bg_data_url(url: &str) -> Result<String, String> {
    let cache = wallpapers_cache_dir().ok_or("No se encuentra la carpeta de caché.")?;
    let path = fetch_cached(&UreqHttp::new(), &cache, url).map_err(|e| e.to_string())?;
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    image_data_url_from_bytes(&bytes).ok_or_else(|| "El fondo descargado no es una imagen válida.".into())
}

// ---- configuracion en <nitro_dir>\config.txt (lineas clave=valor) ----
fn config_path() -> Option<PathBuf> {
    Some(nitro_dir()?.join("config.txt"))
}

fn get_key(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(config_path()?).ok()?;
    text.lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn set_key(key: &str, value: &str) {
    let Some(path) = config_path() else { return };
    let clean_val = value.replace(['\r', '\n'], "");
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split_once('=').map(|(k, _)| k != key).unwrap_or(false))
        .map(String::from)
        .collect();
    lines.push(format!("{key}={clean_val}"));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, lines.join("\n"));
}

/// Los ids de tema solo llevan letras, numeros y guiones (se validan antes de guardar).
fn valid_theme(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Fondo propio: solo una imagen en data URL (data:image/...;base64,...) y de tamano razonable.
fn valid_bg(d: &str) -> bool {
    d.starts_with("data:image/")
        && d.len() <= 8_000_000
        && d.chars().all(|c| c.is_ascii_alphanumeric() || "+/=:;,-".contains(c))
}

/// Ajustes de calidad: un objeto JSON corto con un conjunto cerrado de caracteres (se inyecta en la pagina).
fn valid_quality(q: &str) -> bool {
    q.starts_with('{')
        && q.ends_with('}')
        && q.len() <= 512
        && q.chars().all(|c| c.is_ascii_alphanumeric() || "{}\":,._ -".contains(c))
}

/// Escapa un texto para meterlo entre comillas dobles en JavaScript (conserva tildes).
fn js_str(s: &str) -> String {
    s.chars()
        .flat_map(|c| match c {
            '\\' => vec!['\\', '\\'],
            '"' => vec!['\\', '"'],
            '<' => "\\u003c".chars().collect(),
            c if c.is_control() => vec![' '],
            c => vec![c],
        })
        .collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Mensaje claro para el usuario segun el fallo del registro.
fn regist_error_text(e: &RegistError) -> String {
    use RegistError as E;
    match e {
        E::BadAccountId => "Primero inicia sesión con PSN (pestaña Cuenta PSN): no hay Account-ID válido.".into(),
        E::BadHost => "La dirección de la consola no es válida.".into(),
        E::Timeout => "La consola no respondió. Comprueba que está encendida, en la misma red y con la pantalla de vincular abierta.".into(),
        E::Http { status, reason } => format!(
            "La consola rechazó el registro (HTTP {status}{}). El PIN suele haber caducado o ser incorrecto: genera uno nuevo.",
            reason.map(|r| format!(", motivo {r:#x}")).unwrap_or_default()
        ),
        E::InvalidResponse => "La consola respondió algo inesperado.".into(),
        E::Network(m) => format!("Error de red: {}", js_safe(m)),
        E::Failed => "No se pudo preparar la petición de registro.".into(),
        E::Canceled => "Registro cancelado.".into(),
    }
}

fn js_safe(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || " .,:;_-+/=()".contains(*c))
        .collect()
}

fn render(tab: &str, error: Option<&str>) -> String {
    let raw_theme = get_key("theme").filter(|t| valid_theme(t)).unwrap_or_else(|| "ps5".into());
    let theme = if raw_theme == "ps1-clasico" {
        "ps1".to_string()
    } else {
        raw_theme
    };
    let account = get_key("account").map(|a| js_safe(&a)).unwrap_or_else(|| "_".into());
    let error = error.map(js_safe).unwrap_or_else(|| "_".into());
    let saved_bg = get_key(&format!("bg-{theme}"));
    let bg = match saved_bg.as_deref() {
        Some("none") => "_".into(),
        Some(d) if valid_bg(d) => d.to_string(),
        _ => wallpapers_dir()
            .and_then(|d| read_theme_wallpaper_data_url(&d, &theme))
            .unwrap_or_else(|| "_".into()),
    };
    let quality = get_key("quality").filter(|q| valid_quality(q)).unwrap_or_else(|| "{}".into());
    let frame = get_key("frame").filter(|f| valid_frame(f)).unwrap_or_else(|| "none".into());
    let frame_on = get_key("frame-on").map(|v| v != "0").unwrap_or(true);
    let frame_th = get_key("frame-th")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| *n <= 40)
        .unwrap_or(14);
    let pre = get_key("prerelease").map(|v| v == "1").unwrap_or(false);
    let onboarding_seen = get_key("onboarding-seen").as_deref() == Some("1") || account != "_";
    let frame_json = format!("{{\"id\":\"{frame}\",\"on\":{frame_on},\"th\":{frame_th}}}");
    UI.replace("__FRAME__", &frame_json)
        .replace("__QUALITY__", &quality)
        .replace("__THEME__", &theme)
        .replace("__ACCOUNT__", &account)
        .replace("__TAB__", tab)
        .replace("__ERROR__", &error)
        .replace("__BG__", &bg)
        .replace("__VER__", APP_VERSION)
        .replace("__PRE__", if pre { "true" } else { "false" })
        .replace("</body>", concat!(include_str!("input_profiles.html"), "\n</body>"))
        .replace("<!--NITROPLAY_ONBOARDING-->", include_str!("onboarding.html"))
        .replace("__ONBOARDING_SEEN__", if onboarding_seen { "true" } else { "false" })
}

fn fetch_account_id(code: &str) -> Result<String, String> {
    let auth = basic_auth_header();
    let body = token_body(code);
    let token_json = ureq::post(TOKEN_URL)
        .header("Authorization", auth.as_str())
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .send(body.as_str())
        .map_err(|e| format!("token: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("token (lectura): {e}"))?;
    let access = parse_access_token(&token_json).ok_or("la respuesta no trae access_token")?;
    let user_json = ureq::get(format!("{TOKEN_URL}/{access}").as_str())
        .header("Authorization", auth.as_str())
        .header("Accept", "application/json")
        .call()
        .map_err(|e| format!("usuario: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("usuario (lectura): {e}"))?;
    let user_id = parse_user_id(&user_json).ok_or("la respuesta no trae user_id")?;
    Ok(account_id_base64(user_id))
}

/// Icono oficial de NitroPlay (gui/nitroplay.ico, 256x256), en RGBA crudo.
fn make_icon() -> Option<Icon> {
    Icon::from_rgba(include_bytes!("icon-256.rgba").to_vec(), 256, 256).ok()
}

fn saved_console_ips() -> Vec<IpAddr> {
    let Some(path) = config_path() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    text.lines()
        .filter_map(|l| l.split_once('='))
        .filter_map(|(k, _)| k.strip_prefix("console-"))
        .filter(|rest| !rest.starts_with("id-"))
        .filter_map(|ip_s| ip_s.trim().parse::<IpAddr>().ok())
        .collect()
}

/// Busca una consola guardada en memoria por `host_id` o IP (resuelve cambios de IP por DHCP).
fn lookup_saved_console_entry(
    config_text: &str,
    ip: &str,
    host_id: Option<&str>,
) -> Option<(String, Option<String>)> {
    let parse_kv = |key: &str| -> Option<String> {
        config_text
            .lines()
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };

    let hid = host_id
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|h| h.to_ascii_lowercase());
    if let Some(ref id_low) = hid {
        if let Some(v) = parse_kv(&format!("console-id-{id_low}")) {
            return Some((v, Some(id_low.clone())));
        }
    }
    if let Some(v) = parse_kv(&format!("console-{ip}")) {
        let mac = v
            .split('|')
            .nth(1)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| m.to_ascii_lowercase());
        return Some((v, mac));
    }
    let id_target = hid.as_deref()?;
    for line in config_text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        if !k.trim().starts_with("console-") {
            continue;
        }
        let val = v.trim();
        let Some(mac) = val.split('|').nth(1) else { continue };
        if mac.trim().eq_ignore_ascii_case(id_target) {
            return Some((val.to_string(), Some(id_target.to_string())));
        }
    }
    None
}

/// Busca el registro guardado por IP o por `host_id` (resuelve cambios de IP por DHCP del router).
fn find_saved_console(ip: &str, host_id: Option<&str>) -> Option<String> {
    let path = config_path()?;
    let text = std::fs::read_to_string(path).ok()?;
    let (val, mac_opt) = lookup_saved_console_entry(&text, ip, host_id)?;
    set_key(&format!("console-{ip}"), &val);
    if let Some(mac) = mac_opt {
        set_key(&format!("console-id-{mac}"), &val);
    }
    Some(val)
}

fn consoles_json() -> String {
    let extra = saved_console_ips();
    let list = scan_lan_with_targets(Duration::from_secs(4), &extra);
    let items: Vec<serde_json::Value> = list
        .into_iter()
        .map(|d| {
            let st = match d.console.state {
                ConsoleState::Ready => "ready",
                ConsoleState::Standby => "standby",
                ConsoleState::Unknown => "unknown",
            };
            let registered = find_saved_console(&d.ip, Some(&d.console.host_id)).is_some();
            json!({
                "n": d.console.name,
                "ip": d.ip,
                "t": d.console.kind,
                "id": d.console.host_id,
                "s": d.console.state.label(),
                "code": d.console.state.protocol_code(),
                "st": st,
                "reg": registered,
            })
        })
        .collect();
    serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
}

fn wakeup_saved_console(ip: &str) -> Result<(String, String, String), String> {
    let saved = find_saved_console(ip, None).ok_or_else(|| {
        "Esta consola aún no está vinculada en este PC. Vincúlala primero con el PIN de 8 dígitos.".to_string()
    })?;
    let parts: Vec<&str> = saved.split('|').collect();
    if parts.len() < 3 {
        return Err("Los datos guardados de la consola están incompletos. Vuelve a vincularla.".into());
    }
    let gen = if parts[0] == "ps5" {
        Generation::Ps5
    } else {
        Generation::Ps4
    };
    let reg_bytes = hex_decode(parts[2]).ok_or("rp_regist_key guardada no válida.")?;
    let cred = user_credential_from_regist_key(&reg_bytes).map_err(|e| e.to_string())?;
    let res = wakeup(ip, gen, cred).map_err(|e| e.to_string())?;
    let msg = if res.transitioned_from_standby() {
        format!(
            "Consola encendida ({} -> {}).",
            res.initial_state.protocol_code(),
            res.current_state.protocol_code()
        )
    } else {
        format!("Consola lista ({}).", res.current_state.protocol_code())
    };
    Ok((
        res.current_state.protocol_code().to_string(),
        res.current_state.label().to_string(),
        msg,
    ))
}

fn video_profile_from_config() -> VideoProfile {
    let q = get_key("quality")
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| json!({}));
    let hdr_requested = q.get("hdr").and_then(|v| v.as_bool()).unwrap_or(false);
    let codec_str = q.get("codec").and_then(|v| v.as_str()).unwrap_or("h264");
    // NV12 and the current DX12 presentation path are SDR. Do not request
    // console HDR until P010 + PQ output or a verified tone mapper is available.
    if hdr_requested {
        log_line("Vídeo: HDR solicitado en ajustes antiguos; usando SDR para evitar colores incorrectos.");
    }
    let mut codec = if codec_str == "h265" { VideoCodec::H265 } else { VideoCodec::H264 };
    if codec != VideoCodec::H264 && !video_decoder::MfVideoDecoder::supports_codec(codec) {
        codec = VideoCodec::H264;
    }
    let res = q.get("res").and_then(|v| v.as_str()).unwrap_or("1080");
    let mut prof = if res == "720" {
        VideoProfile::preset_720p60(codec)
    } else {
        VideoProfile::preset_1080p60(codec)
    };
    if q.get("fps").and_then(|v| v.as_str()) == Some("30") {
        prof.max_fps = 30;
    }
    if q.get("br").and_then(|v| v.as_str()) == Some("manual") {
        if let Some(kbps) = q
            .get("kbps")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&k| (1000..=50000).contains(&k))
        {
            prof.bitrate_kbps = kbps;
        }
    }
    prof
}

fn session_config_from_saved(ip: &str) -> Result<SessionConfig, String> {
    let saved = find_saved_console(ip, None).ok_or_else(|| {
        "Esta consola aún no está vinculada en este PC. Vincúlala primero con el PIN de 8 dígitos.".to_string()
    })?;
    let parts: Vec<&str> = saved.split('|').collect();
    if parts.len() < 4 {
        return Err("Los datos guardados de la consola están incompletos. Vuelve a vincularla.".into());
    }
    let is_ps5 = parts[0] == "ps5";
    let reg_vec = hex_decode(parts[2]).ok_or("rp_regist_key guardada no válida.")?;
    let key_vec = hex_decode(parts[3]).ok_or("rp_key guardada no válida.")?;
    let rp_regist_key: [u8; 16] = reg_vec
        .try_into()
        .map_err(|_| "rp_regist_key no tiene 16 bytes.".to_string())?;
    let rp_key: [u8; 16] = key_vec
        .try_into()
        .map_err(|_| "rp_key no tiene 16 bytes.".to_string())?;
    let mut cfg = SessionConfig::new(ip, is_ps5, rp_regist_key, rp_key);
    cfg.video = video_profile_from_config();
    Ok(cfg)
}

fn video_color_preference() -> String {
    let q = get_key("quality")
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| json!({}));
    match q.get("color").and_then(|v| v.as_str()) {
        Some("natural") => "natural",
        Some("vivid") => "vivid",
        _ => "auto",
    }.into()
}

fn sharpness_from_config() -> f32 {
    let q = get_key("quality")
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| json!({}));
    match q.get("sharp").and_then(|v| v.as_str()).unwrap_or("0") {
        "1" => 0.35,
        "2" => 0.65,
        "3" => 1.0,
        _ => 0.0,
    }
}

fn active_frame_overlay() -> (bool, Option<stream_window::FrameOverlaySpec>) {
    let frame_on = get_key("frame-on").as_deref() != Some("0");
    let frame_id = get_key("frame").unwrap_or_else(|| "none".into());
    let Some(id) = frame_id.strip_prefix("u-").filter(|s| valid_pack_id(s)) else {
        return (frame_on, None);
    };
    let Some(theme) = collect_themes().into_iter().find(|t| t.meta.id == id) else {
        return (frame_on, None);
    };
    let vp = theme
        .meta
        .viewport
        .map(|v| [v.x as f32, v.y as f32, v.w as f32, v.h as f32]);
    (
        frame_on,
        stream_window::load_frame_overlay(&theme.frame_path, vp),
    )
}

fn stop_active_session(
    sess_slot: &Arc<Mutex<Option<NitroPlaySession>>>,
    stream_stop_slot: &Arc<Mutex<Option<Arc<AtomicBool>>>>,
    ctrl_slot: &Arc<Mutex<Option<ControllerHandle>>>,
) {
    if let Some(stop) = stream_stop_slot.lock().unwrap().take() {
        stop.store(true, Ordering::SeqCst);
    }
    *ctrl_slot.lock().unwrap() = None;
    *sess_slot.lock().unwrap() = None;
}

fn log_line(msg: &str) {
    let Some(dir) = nitro_dir() else { return };
    let path = dir.join("nitroplay.log");
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        log_line(&format!("PANIC: {info}"));
    }));
}

fn spawn_takion_worker(
    mut takion: TakionStreamSession,
    cfg: SessionConfig,
    session_id: String,
    proxy: tao::event_loop::EventLoopProxy<UiEvent>,
    stop_flag: Arc<AtomicBool>,
    ctrl_slot: Arc<Mutex<Option<ControllerHandle>>>,
    queued_frames: Arc<AtomicUsize>,
) {
    *ctrl_slot.lock().unwrap() = Some(takion.controller.clone());
    stream_window::spawn_xinput_poller(takion.controller.clone(), Arc::clone(&stop_flag));
    log_line(&format!("Takion iniciado ({}x{}), solicitando OpenStreamWindow...", cfg.video.width, cfg.video.height));
    let _ = proxy.send_event(UiEvent::OpenStreamWindow {
        width: cfg.video.width,
        height: cfg.video.height,
        title: format!("NitroPlay DX12 — {}", cfg.host),
        sharpness: sharpness_from_config(),
    });

    std::thread::spawn(move || {
        let mut decoder: Option<video_decoder::MfVideoDecoder> = None;
        let mut audio = None;
        let mut cur_codec = cfg.video.codec;
        let mut cur_w = cfg.video.width;
        let mut cur_h = cfg.video.height;
        let mut saved_header: Option<Vec<u8>> = None;
        let mut sent_header_with_idr = false;
        let mut configured = false;
        let mut ping_probe = None;
        let mut video_received = 0u64;
        let mut video_input_bytes = 0u64;
        let mut video_decoded = 0u64;
        let mut video_queued = 0u64;
        let mut decode_errors = 0u64;
        let mut last_decode_error = None::<String>;
        let mut fps_tick = Instant::now();
        let mut stats_log_tick = Instant::now();

        while !stop_flag.load(Ordering::Relaxed) {
            match takion.events.recv_timeout(Duration::from_millis(12)) {
                Ok(StreamEvent::Connecting(msg)) => {
                    let _ = proxy.send_event(UiEvent::SessionUpdate(session_json(
                        "connected",
                        &msg,
                        &session_id,
                        false,
                        0,
                    )));
                }
                Ok(StreamEvent::Connected {
                    width,
                    height,
                    codec,
                }) => {
                    cur_w = width;
                    cur_h = height;
                    cur_codec = codec;
                    log_line(&format!("StreamEvent::Connected {width}x{height} {codec:?}"));
                    if ping_probe.is_none() {
                        ping_probe = Some(stream_ping::PingProbe::start(&cfg.host, Arc::clone(&stop_flag)));
                    }
                    let _ = proxy.send_event(UiEvent::SessionUpdate(session_json(
                        "connected",
                        &format!("Streaming {width}x{height} ({codec:?}) en wgpu DX12."),
                        &session_id,
                        false,
                        0,
                    )));
                }
                Ok(StreamEvent::VideoConfig {
                    width,
                    height,
                    codec,
                    header_annex_b,
                    ..
                }) => {
                    cur_w = width;
                    cur_h = height;
                    cur_codec = codec;
                    log_line(&format!("VideoConfig {width}x{height} {codec:?} header={}B", header_annex_b.len()));
                    match video_decoder::MfVideoDecoder::new(codec, width, height) {
                        Ok(mut dec) => {
                            saved_header = (!header_annex_b.is_empty()).then_some(header_annex_b);
                            sent_header_with_idr = false;
                            if let Some(ref hdr) = saved_header {
                                let _ = dec.decode_annex_b(hdr);
                            }
                            decoder = Some(dec);
                            if !configured {
                                configured = true;
                                fps_tick = Instant::now();
                                stats_log_tick = Instant::now();
                            }
                        }
                        Err(e) => {
                            let _ = proxy.send_event(UiEvent::SessionUpdate(session_json(
                                "error",
                                &format!("Error abriendo decodificador Windows: {e}"),
                                &session_id,
                                false,
                                0,
                            )));
                            break;
                        }
                    }
                }
                Ok(StreamEvent::VideoFrame {
                    is_keyframe,
                    annex_b,
                    ..
                }) => {
                    video_received += 1;
                    video_input_bytes += annex_b.len() as u64;
                    if !configured {
                        configured = true;
                        fps_tick = Instant::now();
                        stats_log_tick = Instant::now();
                    }
                    if decoder.is_none() {
                        match video_decoder::MfVideoDecoder::new(cur_codec, cur_w, cur_h) {
                            Ok(mut dec) => {
                                if let Some(ref hdr) = saved_header {
                                    let _ = dec.decode_annex_b(hdr);
                                }
                                decoder = Some(dec);
                            }
                            Err(e) => {
                                let _ = proxy.send_event(UiEvent::SessionUpdate(session_json(
                                    "error",
                                    &format!("Error inicializando decodificador MFT: {e}"),
                                    &session_id,
                                    false,
                                    0,
                                )));
                                break;
                            }
                        }
                    }
                    let Some(dec) = decoder.as_mut() else { continue };
                    let decoded = if is_keyframe && !sent_header_with_idr {
                        sent_header_with_idr = true;
                        if let Some(ref hdr) = saved_header {
                            if !annex_b.starts_with(hdr) {
                                let mut combined = Vec::with_capacity(hdr.len() + annex_b.len());
                                combined.extend_from_slice(hdr);
                                combined.extend_from_slice(&annex_b);
                                dec.decode_annex_b(&combined)
                            } else {
                                dec.decode_annex_b(&annex_b)
                            }
                        } else {
                            dec.decode_annex_b(&annex_b)
                        }
                    } else {
                        dec.decode_annex_b(&annex_b)
                    };
                    match decoded {
                        Ok(frames) => {
                            video_decoded += frames.len() as u64;
                            if let Some(last) = frames.into_iter().last() {
                                if queued_frames.load(Ordering::Relaxed) < 3 {
                                    queued_frames.fetch_add(1, Ordering::SeqCst);
                                    if proxy.send_event(UiEvent::StreamVideoFrame(last)).is_ok() {
                                        video_queued += 1;
                                    } else {
                                        let _ = queued_frames.fetch_update(
                                            Ordering::SeqCst, Ordering::SeqCst,
                                            |n| Some(n.saturating_sub(1)),
                                        );
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            decode_errors += 1;
                            last_decode_error = Some(e);
                        }
                    }
                }
                Ok(StreamEvent::AudioConfig(format)) => {
                    let output = audio.get_or_insert_with(stream_audio::AudioPlayback::spawn);
                    output.configure(format);
                }
                Ok(StreamEvent::AudioPacket(packet)) => {
                    let output = audio.get_or_insert_with(stream_audio::AudioPlayback::spawn);
                    output.packet(packet);
                }
                Ok(StreamEvent::DebugLog(_)) => {}
                Ok(StreamEvent::Error(e)) => {
                    let _ = proxy.send_event(UiEvent::SessionUpdate(session_json(
                        "error",
                        &format!("Streaming detenido: {e}"),
                        &session_id,
                        false,
                        0,
                    )));
                    break;
                }
                Ok(StreamEvent::Disconnected(reason)) => {
                    let _ = proxy.send_event(UiEvent::SessionUpdate(session_json(
                        "idle",
                        &format!("Streaming finalizado: {reason}"),
                        "",
                        false,
                        0,
                    )));
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }

            // Compare network delivery, decoding and render submissions even if no video arrives.
            let elapsed = fps_tick.elapsed();
            if configured && elapsed >= Duration::from_secs(1) {
                let per_sec = |n: u64| (n as f64 / elapsed.as_secs_f64()).round() as u64;
                let input_fps = per_sec(video_received);
                let decoded_fps = per_sec(video_decoded);
                let queued_fps = per_sec(video_queued);
                let video_kbps = (video_input_bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1000.0).round() as u64;
                let _ = proxy.send_event(UiEvent::StreamStats(stream_window::StreamStats {
                    received_fps: input_fps,
                    decoded_fps,
                    presented_fps: 0,
                    video_kbps,
                    ping_ms: ping_probe.as_ref().and_then(stream_ping::PingProbe::last_ms),
                    sample_secs: elapsed.as_secs_f64(),
                }));
                let status = format!(
                    "Vídeo {cur_w}x{cur_h} · {input_fps} FPS recibidos / {decoded_fps} decodificados / {queued_fps} enviados a pantalla"
                );
                let (state, status) = if let Some(ref error) = last_decode_error {
                    ("error", format!("{status} · Error de decodificación: {error}"))
                } else {
                    ("connected", status)
                };
                if stats_log_tick.elapsed() >= Duration::from_secs(5) {
                    log_line(&format!(
                        "Video stats: {cur_w}x{cur_h} {cur_codec:?} input={input_fps}fps decode={decoded_fps}fps enqueue={queued_fps}fps dropped={} decode_errors={decode_errors}",
                        video_decoded.saturating_sub(video_queued),
                    ));
                    if let Some(ref error) = last_decode_error {
                        log_line(&format!("MFT decoder: {error}"));
                    }
                    stats_log_tick = Instant::now();
                }
                let _ = proxy.send_event(UiEvent::SessionUpdate(session_json(
                    state, &status, &session_id, false, 0,
                )));
                video_received = 0;
                video_input_bytes = 0;
                video_decoded = 0;
                video_queued = 0;
                decode_errors = 0;
                last_decode_error = None;
                fps_tick = Instant::now();
            }
        }

        stop_flag.store(true, Ordering::SeqCst);
        *ctrl_slot.lock().unwrap() = None;
        takion.stop();
        let _ = proxy.send_event(UiEvent::CloseStreamWindow);
    });
}

fn session_json(state: &str, msg: &str, session_id: &str, need_pin: bool, heartbeats: u64) -> String {
    json!({
        "state": state,
        "msg": msg,
        "session_id": session_id,
        "need_pin": need_pin,
        "heartbeats": heartbeats,
    })
    .to_string()
}

fn serialize_release(r: &Release) -> serde_json::Value {
    let asset = r.asset_for(Platform::Windows);
    json!({
        "version": r.version,
        "title": r.title,
        "date": r.date,
        "is_prerelease": r.is_prerelease,
        "notes": r.notes_markdown,
        "html_url": r.html_url,
        "has_asset": asset.is_some(),
        "asset_name": asset.map(|a| a.name.as_str()).unwrap_or(""),
        "asset_size": asset.map(|a| a.size).unwrap_or(0),
    })
}

fn run_update_check(latest_slot: &Arc<Mutex<Option<Release>>>) -> String {
    let include_pre = get_key("prerelease").map(|v| v == "1").unwrap_or(false);
    match check_updates(&UreqHttp::new(), APP_VERSION, include_pre) {
        Ok(status) => {
            *latest_slot.lock().unwrap() = status.latest.clone();
            let news: Vec<serde_json::Value> = status.news.iter().map(serialize_release).collect();
            json!({
                "ok": true,
                "current": status.current,
                "include_pre": include_pre,
                "update_available": status.update_available,
                "latest": status.latest.as_ref().map(serialize_release),
                "news": news,
            })
            .to_string()
        }
        Err(e) => json!({
            "ok": false,
            "current": APP_VERSION,
            "include_pre": include_pre,
            "msg": e.to_string(),
        })
        .to_string(),
    }
}

fn download_latest_update(
    latest_slot: &Arc<Mutex<Option<Release>>>,
    downloaded_slot: &Arc<Mutex<Option<PathBuf>>>,
    proxy: &tao::event_loop::EventLoopProxy<UiEvent>,
) -> Result<String, String> {
    let rel = latest_slot
        .lock()
        .unwrap()
        .clone()
        .ok_or("Primero busca actualizaciones para obtener la release.")?;
    let asset = rel
        .asset_for(Platform::Windows)
        .cloned()
        .ok_or("Esta release no incluye ejecutable para Windows. Ábrela en GitHub.")?;
    let http = UreqHttp::new();
    let sums = fetch_checksums(&http, &rel).map_err(|e| e.to_string())?;
    let dir = updates_dir();
    let _ = std::fs::create_dir_all(&dir);
    let mut last_emit = 0u64;
    let path = download_asset(&asset, sums.as_deref(), &dir, &mut |done, total| {
        if done.saturating_sub(last_emit) >= 128 * 1024 || (total > 0 && done >= total) {
            last_emit = done;
            let _ = proxy.send_event(UiEvent::UpdateProgress(done, total));
        }
    })?;
    *downloaded_slot.lock().unwrap() = Some(path.clone());
    Ok(path.to_string_lossy().into_owned())
}

/// Instala los marcos embebidos de fabrica en `<nitro_dir>` (carpeta del proyecto) y limpia antiguos marcos mal clasificados de v1.
fn install_default_themes() {
    let Some(root) = nitro_dir() else { return };
    if project_root().is_some() {
        let local_cfg = root.join("config.txt");
        if !local_cfg.is_file() {
            if let Some(old_cfg) = std::env::var_os("APPDATA")
                .map(|a| PathBuf::from(a).join("NitroPlay").join("config.txt"))
                .filter(|p| p.is_file())
            {
                let _ = std::fs::copy(old_cfg, &local_cfg);
            }
        }
    }
    if DEFAULT_THEMES_ZIP.len() <= 22 {
        return;
    }
    let need_v1_cleanup =
        get_key("default-pack-v2").is_none() && get_key("default-pack-v3").is_none();
    let need_install = get_key("default-pack-v3").is_none();
    let count = packs_dir().map(|d| scan_themes_dir(&d).len()).unwrap_or(0);
    if need_v1_cleanup {
        let root_names = zip_root_image_names(std::io::Cursor::new(DEFAULT_THEMES_ZIP));
        let root_slugs: HashSet<String> = root_names.iter().map(|n| slug_id_from_filename(n)).collect();
        let root_lower: HashSet<String> = root_names.iter().map(|n| n.to_ascii_lowercase()).collect();
        if let Some(fondos) = appdata_wallpapers_dir() {
            if let Ok(rd) = std::fs::read_dir(&fondos) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if !p.is_file() {
                        continue;
                    }
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    if root_lower.contains(&fname.to_ascii_lowercase())
                        || root_slugs.contains(&slug_id_from_filename(&fname))
                    {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
        }
    }
    if need_install || count == 0 {
        if import_zip_optional(std::io::Cursor::new(DEFAULT_THEMES_ZIP), &root).is_ok() {
            set_key("default-pack-v2", "1");
            set_key("default-pack-v3", "1");
        }
    }
}

fn main() {
    install_panic_hook();
    log_line("Inicio de NitroPlay GUI");
    if std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").is_none() {
        if let Some(dir) = nitro_dir().map(|d| d.join("webview2")) {
            let _ = std::fs::create_dir_all(&dir);
            std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", dir);
        }
    }
    install_default_themes();
    let event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("NitroPlay")
        .with_visible(false)
        .with_maximized(true)
        .with_window_icon(make_icon())
        .build(&event_loop)
        .unwrap();

    let active_session: Arc<Mutex<Option<NitroPlaySession>>> = Arc::new(Mutex::new(None));
    let active_stream_stop: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
    let active_controller: Arc<Mutex<Option<ControllerHandle>>> = Arc::new(Mutex::new(None));
    let queued_frames = Arc::new(AtomicUsize::new(0));
    let latest_release: Arc<Mutex<Option<Release>>> = Arc::new(Mutex::new(None));
    let downloaded_update: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let theme_dl_active = Arc::new(AtomicBool::new(false));
    let main_window_id = window.id();

    let nav_proxy = proxy.clone();
    let ipc_proxy = proxy.clone();
    let sess_ipc = Arc::clone(&active_session);
    let stream_stop_ipc = Arc::clone(&active_stream_stop);
    let ctrl_ipc = Arc::clone(&active_controller);
    let q_frames_ipc = Arc::clone(&queued_frames);
    let latest_ipc = Arc::clone(&latest_release);
    let dl_ipc = Arc::clone(&downloaded_update);
    let dl_themes_flag = Arc::clone(&theme_dl_active);

    let webview = WebViewBuilder::new()
        .with_background_color((9, 14, 27, 255))
        .with_html(render("inicio", None))
        .with_navigation_handler(move |url: String| {
            if url.starts_with(REDIRECT_URI) {
                if let Some(code) = code_from_redirect_url(&url) {
                    let _ = nav_proxy.send_event(UiEvent::Code(code));
                }
                return false;
            }
            true
        })
        .with_ipc_handler(move |req| {
            let msg: &str = req.body();
            if msg == "input-profile-load" {
                let payload = json!({"data":input_profiles::document(),"message":""});
                let _ = ipc_proxy.send_event(UiEvent::InputProfilesChanged(payload.to_string(), false));
            } else if let Some(raw) = msg.strip_prefix("input-profile-save:") {
                let (payload, saved) = match input_profiles::save(raw) {
                    Ok(data) => (json!({"data":data,"message":"Perfil guardado y activo."}), true),
                    Err(message) => (json!({"message":message}), false),
                };
                let _ = ipc_proxy.send_event(UiEvent::InputProfilesChanged(payload.to_string(), saved));
            } else if msg == "boot-mounted" {
                let _ = ipc_proxy.send_event(UiEvent::ShowMainWindow);
            } else if msg == "onboarding-seen" {
                set_key("onboarding-seen", "1");
            } else if msg == "login" {
                let _ = ipc_proxy.send_event(UiEvent::Login);
            } else if msg == "scan" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::Consoles(consoles_json()));
                });
            } else if let Some(ip_str) = msg.strip_prefix("wakeup:") {
                let p = ipc_proxy.clone();
                let Ok(ip) = ip_str.trim().parse::<IpAddr>() else {
                    let _ = p.send_event(UiEvent::Wakeup(
                        ip_str.to_string(),
                        Err("La dirección de la consola no es válida.".into()),
                    ));
                    return;
                };
                let ip_s = ip.to_string();
                std::thread::spawn(move || {
                    let res = wakeup_saved_console(&ip_s);
                    let _ = p.send_event(UiEvent::Wakeup(ip_s, res));
                });
            } else if let Some(ip_str) = msg.strip_prefix("connect:") {
                let p = ipc_proxy.clone();
                let Ok(ip) = ip_str.trim().parse::<IpAddr>() else {
                    let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                        "error",
                        "La dirección de la consola no es válida.",
                        "",
                        false,
                        0,
                    )));
                    return;
                };
                let ip_s = ip.to_string();
                let cfg = match session_config_from_saved(&ip_s) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                            "error",
                            &e,
                            "",
                            false,
                            0,
                        )));
                        return;
                    }
                };
                stop_active_session(&sess_ipc, &stream_stop_ipc, &ctrl_ipc);
                let _ = ipc_proxy.send_event(UiEvent::CloseStreamWindow);
                let sess_slot = Arc::clone(&sess_ipc);
                let stop_slot = Arc::clone(&stream_stop_ipc);
                let ctrl_slot = Arc::clone(&ctrl_ipc);
                let q_slot = Arc::clone(&q_frames_ipc);
                let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                    "connecting",
                    &format!("Conectando sesión NitroPlay con {ip_s}:{}...", cfg.port),
                    "",
                    false,
                    0,
                )));
                std::thread::spawn(move || {
                    let mut woken = false;
                    if let Ok(ip_addr) = ip_s.parse::<IpAddr>() {
                        let devs = scan_lan_with_targets(Duration::from_millis(850), &[ip_addr]);
                        if devs.iter().any(|d| d.ip == ip_s && d.console.state == ConsoleState::Standby) {
                            let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                "connecting",
                                "Consola en reposo (620): despertando PS5...",
                                "",
                                false,
                                0,
                            )));
                            let _ = wakeup_saved_console(&ip_s);
                            woken = true;
                            std::thread::sleep(Duration::from_millis(1800));
                        }
                    }

                    let mut start_res = PlayStationBackend.start_session(&cfg);
                    for attempt in 0..5 {
                        if !matches!(
                            start_res,
                            Err(nitroplay_core::session::SessionError::ConnectionRefused)
                        ) {
                            break;
                        }
                        if !woken {
                            let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                "connecting",
                                "Puerto cerrado; intentando despertar consola...",
                                "",
                                false,
                                0,
                            )));
                            let _ = wakeup_saved_console(&ip_s);
                            woken = true;
                        } else if attempt == 0 {
                            let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                "connecting",
                                "PS5 encendiéndose; esperando servicio de Uso a distancia...",
                                "",
                                false,
                                0,
                            )));
                        }
                        std::thread::sleep(Duration::from_millis(1500));
                        start_res = PlayStationBackend.start_session(&cfg);
                    }
                    match start_res {
                    Ok(sess) => {
                        let sid = sess.session_id.clone();
                        let state_str = if sid.is_empty() { "pin" } else { "connected" };
                        let msg_str = if sid.is_empty() {
                            "La consola solicita el PIN de inicio de sesión."
                        } else {
                            "Sesión NitroPlay activa. Abriendo streaming de vídeo DX12..."
                        };
                        let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                            state_str,
                            msg_str,
                            &sid,
                            sid.is_empty(),
                            0,
                        )));

                        let mut takion_started = false;
                        if !sid.is_empty() {
                            match sess.start_takion_stream(Some(&sid)) {
                                Ok(takion) => {
                                    takion_started = true;
                                    let sf = Arc::new(AtomicBool::new(false));
                                    *stop_slot.lock().unwrap() = Some(Arc::clone(&sf));
                                    spawn_takion_worker(
                                        takion,
                                        cfg.clone(),
                                        sid.clone(),
                                        p.clone(),
                                        sf,
                                        Arc::clone(&ctrl_slot),
                                        Arc::clone(&q_slot),
                                    );
                                }
                                Err(e) => {
                                    let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                        "error",
                                        &format!("No se pudo abrir streaming Takion UDP 9296: {e}"),
                                        &sid,
                                        false,
                                        0,
                                    )));
                                }
                            }
                        }

                        *sess_slot.lock().unwrap() = Some(sess);

                        let mut hb_count = 0u64;
                        let mut cur_sid = sid;
                        loop {
                            std::thread::sleep(Duration::from_millis(120));
                            let mut pending = Vec::new();
                            let mut launch_takion: Option<Result<TakionStreamSession, String>> = None;
                            {
                                let guard = sess_slot.lock().unwrap();
                                let Some(s) = guard.as_ref() else { break };
                                while let Some(ev) = s.try_recv_event() {
                                    if let SessionEvent::Connected { ref session_id, .. } = ev {
                                        if !takion_started && !session_id.is_empty() {
                                            takion_started = true;
                                            launch_takion = Some(s.start_takion_stream(Some(session_id)));
                                        }
                                    }
                                    pending.push(ev);
                                }
                            }
                            if let Some(res) = launch_takion {
                                match res {
                                    Ok(takion) => {
                                        let sf = Arc::new(AtomicBool::new(false));
                                        *stop_slot.lock().unwrap() = Some(Arc::clone(&sf));
                                        let sid_snap = cur_sid.clone();
                                        spawn_takion_worker(
                                            takion,
                                            cfg.clone(),
                                            sid_snap,
                                            p.clone(),
                                            sf,
                                            Arc::clone(&ctrl_slot),
                                            Arc::clone(&q_slot),
                                        );
                                    }
                                    Err(e) => {
                                        let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                            "error",
                                            &format!("No se pudo abrir streaming Takion UDP 9296: {e}"),
                                            &cur_sid,
                                            false,
                                            hb_count,
                                        )));
                                    }
                                }
                            }
                            for ev in pending {
                                match ev {
                                    SessionEvent::Connected { session_id, .. } => {
                                        cur_sid = session_id;
                                        let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                            "connected",
                                            "Sesión NitroPlay activa. Abriendo streaming de vídeo DX12...",
                                            &cur_sid,
                                            false,
                                            hb_count,
                                        )));
                                    }
                                    SessionEvent::LoginPinRequired { pin_incorrect } => {
                                        let m = if pin_incorrect {
                                            "PIN incorrecto. Introduce el PIN de usuario de la consola."
                                        } else {
                                            "La consola solicita el PIN de inicio de sesión."
                                        };
                                        let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                            "pin", m, &cur_sid, true, hb_count,
                                        )));
                                    }
                                    SessionEvent::Heartbeat => {
                                        hb_count += 1;
                                        let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                            "connected",
                                            "Sesión NitroPlay activa.",
                                            &cur_sid,
                                            false,
                                            hb_count,
                                        )));
                                    }
                                    SessionEvent::DisplayState { prohibited } => {
                                        let m = if prohibited {
                                            "La consola ocultó la señal en esta pantalla protegida."
                                        } else {
                                            "Señal de pantalla disponible."
                                        };
                                        let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                            "connected", m, &cur_sid, false, hb_count,
                                        )));
                                    }
                                    SessionEvent::Disconnected(reason) => {
                                        let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                                            "idle", &reason, "", false, hb_count,
                                        )));
                                        stop_active_session(&sess_slot, &stop_slot, &ctrl_slot);
                                        let _ = p.send_event(UiEvent::CloseStreamWindow);
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = p.send_event(UiEvent::SessionUpdate(session_json(
                            "error",
                            &e.to_string(),
                            "",
                            false,
                            0,
                        )));
                    }
                    }
                });
            } else if msg == "session-stop" {
                stop_active_session(&sess_ipc, &stream_stop_ipc, &ctrl_ipc);
                let _ = ipc_proxy.send_event(UiEvent::CloseStreamWindow);
                let _ = ipc_proxy.send_event(UiEvent::SessionUpdate(session_json(
                    "idle",
                    "Sesión desconectada.",
                    "",
                    false,
                    0,
                )));
            } else if msg == "stream-focus" {
                let _ = ipc_proxy.send_event(UiEvent::FocusStreamWindow);
            } else if msg == "stream-fs" {
                let _ = ipc_proxy.send_event(UiEvent::ToggleStreamFullscreen);
            } else if msg == "stream-frame-tog" {
                let _ = ipc_proxy.send_event(UiEvent::ToggleStreamFrame);
            } else if msg == "session-home" {
                if let Some(s) = sess_ipc.lock().unwrap().as_ref() {
                    let _ = s.go_home();
                }
            } else if msg == "session-bed" {
                if let Some(s) = sess_ipc.lock().unwrap().as_ref() {
                    let _ = s.goto_bed();
                }
            } else if let Some(pin) = msg.strip_prefix("session-pin:") {
                if let Some(s) = sess_ipc.lock().unwrap().as_ref() {
                    let _ = s.send_login_pin(pin.trim().as_bytes());
                }
            } else if msg == "check-updates" {
                let p = ipc_proxy.clone();
                let l = Arc::clone(&latest_ipc);
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::UpdateCheck(run_update_check(&l)));
                });
            } else if let Some(v) = msg.strip_prefix("set-prerelease:") {
                set_key("prerelease", if v == "1" { "1" } else { "0" });
                let p = ipc_proxy.clone();
                let l = Arc::clone(&latest_ipc);
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::UpdateCheck(run_update_check(&l)));
                });
            } else if msg == "download-update" {
                let p = ipc_proxy.clone();
                let l = Arc::clone(&latest_ipc);
                let d = Arc::clone(&dl_ipc);
                std::thread::spawn(move || {
                    let res = download_latest_update(&l, &d, &p);
                    let _ = p.send_event(UiEvent::UpdateDownloaded(res));
                });
            } else if msg == "install-update" {
                let path = dl_ipc.lock().unwrap().clone();
                if let Some(downloaded) = path {
                    let is_exe = downloaded
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("exe"))
                        .unwrap_or(false);
                    if is_exe {
                        if let Ok(current_exe) = std::env::current_exe() {
                            if let Ok(script) =
                                windows_update_script(std::process::id(), &downloaded, &current_exe)
                            {
                                let script_path = updates_dir().join("update.cmd");
                                if let Some(pdir) = script_path.parent() {
                                    let _ = std::fs::create_dir_all(pdir);
                                }
                                if std::fs::write(&script_path, script).is_ok()
                                    && std::process::Command::new("cmd")
                                        .arg("/C")
                                        .arg(&script_path)
                                        .spawn()
                                        .is_ok()
                                {
                                    let _ = ipc_proxy.send_event(UiEvent::QuitForUpdate);
                                }
                            }
                        }
                    } else if let Some(dir) = downloaded.parent() {
                        let _ = std::process::Command::new("explorer").arg(dir).spawn();
                    }
                }
            } else if let Some(arg) = msg.strip_prefix("reg:") {
                let parts: Vec<&str> = arg.split('|').collect();
                let p = ipc_proxy.clone();
                let res: Result<(String, bool, u32, String), String> = (|| {
                    if parts.len() != 3 {
                        return Err("Petición de vinculación inválida.".to_string());
                    }
                    let ip: IpAddr = parts[0]
                        .parse()
                        .map_err(|_| "La dirección de la consola no es válida.".to_string())?;
                    let pin = nitroplay_core::pin::parse_pin(parts[2])
                        .map_err(|_| "El PIN tiene que ser de 8 dígitos.".to_string())?;
                    let account = get_key("account")
                        .filter(|a| a.chars().next() != Some('_'))
                        .ok_or("Primero inicia sesión con PSN (pestaña Cuenta PSN).".to_string())?;
                    Ok((ip.to_string(), parts[1] == "ps5", pin, account))
                })();
                match res {
                    Err(e) => {
                        let _ = p.send_event(UiEvent::Reg(Err(e)));
                    }
                    Ok((ip, is_ps5, pin, account)) => {
                        std::thread::spawn(move || {
                            let req = RegistRequest {
                                console_ip: &ip,
                                is_ps5,
                                account_id_b64: &account,
                                pin,
                            };
                            let out = match register(&req) {
                                Ok(c) => {
                                    let mac_hex = hex(&c.server_mac);
                                    let v = format!(
                                        "{}|{}|{}|{}|{}",
                                        if is_ps5 { "ps5" } else { "ps4" },
                                        mac_hex,
                                        hex(&c.rp_regist_key),
                                        hex(&c.rp_key),
                                        c.rp_key_type
                                    );
                                    set_key(&format!("console-{ip}"), &v);
                                    if !mac_hex.is_empty() {
                                        set_key(&format!("console-id-{}", mac_hex.to_ascii_lowercase()), &v);
                                    }
                                    Ok(if c.nickname.is_empty() {
                                        ip
                                    } else {
                                        js_safe(&c.nickname)
                                    })
                                }
                                Err(e) => Err(regist_error_text(&e)),
                            };
                            let _ = p.send_event(UiEvent::Reg(out));
                        });
                    }
                }
            } else if msg == "fs" {
                let _ = ipc_proxy.send_event(UiEvent::Fs);
            } else if msg == "packs" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::Packs(scan_packs()));
                });
            } else if msg == "import-zip" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::Imported(import_pack_zip()));
                });
            } else if msg == "import-wallpapers" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::Imported(import_custom_wallpapers()));
                });
            } else if msg == "import-dir" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::Imported(import_themes_dir()));
                });
            } else if msg == "link-dir" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::Imported(link_themes_dir()));
                });
            } else if msg == "pack-thumbs" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    for t in collect_themes() {
                        let frame_id = format!("u-{}", t.meta.id);
                        if let Some(args) = pack_image_args(&frame_id) {
                            let _ = p.send_event(UiEvent::PackImg(args));
                        }
                    }
                });
            } else if msg == "local-wps" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::LocalWps(local_wallpapers_json()));
                });
            } else if msg == "wp-thumbs" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    let list = collect_local_wallpapers();
                    for (idx, item) in list.into_iter().enumerate() {
                        if let Ok(bytes) = std::fs::read(&item.image_url) {
                            if let Some(d) = image_data_url_from_bytes(&bytes) {
                                let _ = p.send_event(UiEvent::WpThumb(idx, d));
                            }
                        }
                    }
                });
            } else if let Some(idx_s) = msg.strip_prefix("wp-thumb:") {
                if let Ok(idx) = idx_s.parse::<usize>() {
                    let p = ipc_proxy.clone();
                    std::thread::spawn(move || {
                        if let Some(d) = local_wallpaper_data_url(idx) {
                            let _ = p.send_event(UiEvent::WpThumb(idx, d));
                        }
                    });
                }
            } else if let Some(idx_s) = msg.strip_prefix("wp-apply-local:") {
                if let Ok(idx) = idx_s.parse::<usize>() {
                    let p = ipc_proxy.clone();
                    std::thread::spawn(move || {
                        let _ = p.send_event(UiEvent::LocalBg(apply_local_bg_data_url(idx)));
                    });
                }
            } else if let Some(arg) = msg.strip_prefix("wp-search:") {
                let (prov, q) = arg.split_once('|').unwrap_or((arg, ""));
                let (p, prov, q) = (ipc_proxy.clone(), prov.to_string(), q.to_string());
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::WpSearch(search_online_wallpapers(&prov, &q)));
                });
            } else if let Some(url) = msg.strip_prefix("wp-apply-url:") {
                let (p, url) = (ipc_proxy.clone(), url.to_string());
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::OnlineBg(fetch_online_bg_data_url(&url)));
                });
            } else if let Some(url) = msg.strip_prefix("open-url:") {
                if (url.starts_with("https://") || url.starts_with("http://"))
                    && !url.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    let _ = std::process::Command::new("rundll32")
                        .args(["url.dll,FileProtocolHandler", url])
                        .spawn();
                }
            } else if let Some(id) = msg.strip_prefix("pack:") {
                if valid_frame(id) {
                    let (p, id) = (ipc_proxy.clone(), id.to_string());
                    std::thread::spawn(move || {
                        if let Some(args) = pack_image_args(&id) {
                            let _ = p.send_event(UiEvent::PackImg(args));
                        }
                    });
                }
            } else if msg == "open:marcos" {
                if let Some(dir) = packs_dir() {
                    let _ = std::process::Command::new("explorer").arg(dir).spawn();
                }
            } else if let Some(id) = msg.strip_prefix("frame:") {
                if valid_frame(id) {
                    set_key("frame", id);
                    let _ = ipc_proxy.send_event(UiEvent::RefreshStreamFrame);
                }
            } else if let Some(v) = msg.strip_prefix("frame-on:") {
                set_key("frame-on", if v == "0" { "0" } else { "1" });
                let _ = ipc_proxy.send_event(UiEvent::RefreshStreamFrame);
            } else if let Some(v) = msg.strip_prefix("frame-th:") {
                if let Ok(n) = v.parse::<u32>() {
                    if n <= 40 {
                        set_key("frame-th", &n.to_string());
                    }
                }
            } else if msg == "open:fondos" {
                if let Some(dir) = wallpapers_dir() {
                    let _ = std::process::Command::new("explorer").arg(dir).spawn();
                }
            } else if let Some(q) = msg.strip_prefix("quality:") {
                if valid_quality(q) {
                    set_key("quality", q);
                }
            } else if msg == "bg-clear" {
                let t = get_key("theme").unwrap_or_else(|| "ps5".into());
                set_key(&format!("bg-{t}"), "none");
            } else if let Some(d) = msg.strip_prefix("bg:") {
                if valid_bg(d) {
                    let t = get_key("theme").unwrap_or_else(|| "ps5".into());
                    set_key(&format!("bg-{t}"), d);
                }
            } else if let Some(id) = msg.strip_prefix("theme:") {
                if valid_theme(id) {
                    set_key("theme", id);
                    let k = format!("bg-{id}");
                    if get_key(&k).as_deref() == Some("none") {
                        set_key(&k, "");
                    }
                    let d = get_key(&k)
                        .filter(|d| valid_bg(d))
                        .or_else(|| {
                            wallpapers_dir().and_then(|dir| read_theme_wallpaper_data_url(&dir, id))
                        })
                        .unwrap_or_default();
                    let _ = ipc_proxy.send_event(UiEvent::Bg(d));
                }
            } else if msg == "theme-catalog" {
                let p = ipc_proxy.clone();
                let flag = Arc::clone(&dl_themes_flag);
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::ThemeCatalog(theme_catalog_json()));
                    if let Some(fondos_dir) = wallpapers_dir() {
                        for entry in THEME_CATALOG {
                            if let Some(d) = read_theme_wallpaper_data_url(&fondos_dir, entry.id) {
                                let _ = p.send_event(UiEvent::ThemeWp(entry.id.to_string(), d));
                            }
                        }
                    }
                    spawn_theme_downloads(&p, &flag, false);
                });
            } else if msg == "download-themes" {
                spawn_theme_downloads(&ipc_proxy, &dl_themes_flag, true);
            } else if let Some(id) = msg.strip_prefix("theme-wp:") {
                if valid_theme(id) {
                    download_single_theme(id, &ipc_proxy);
                }
            } else if msg == "export-zip" {
                let p = ipc_proxy.clone();
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::Imported(export_pack_zip_dialog()));
                });
            }
        })
        .build(&window)
        .unwrap();

    // Show the shell even if WebView fails to send its startup message.
    let show_fallback = proxy.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(4));
        let _ = show_fallback.send_event(UiEvent::ShowMainWindow);
    });

    let sess_exit = Arc::clone(&active_session);
    let stream_stop_exit = Arc::clone(&active_stream_stop);
    let ctrl_exit = Arc::clone(&active_controller);
    let q_frames_exit = Arc::clone(&queued_frames);
    let mut stream_win: Option<stream_window::StreamWindow> = None;

    event_loop.run(move |event, target, control_flow| {
        *control_flow = stream_win.as_ref().and_then(|sw| sw.keyboard.next_deadline())
            .map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
        match event {
            Event::UserEvent(UiEvent::InputProfilesChanged(payload, saved)) => {
                if saved {
                    if let Some(st) = stream_win.as_mut().and_then(|sw| sw.reload_input_profile()) {
                        if let Some(ctrl) = ctrl_exit.lock().unwrap().as_ref() { ctrl.set_state(st); }
                    }
                }
                let _ = webview.evaluate_script(&format!("window.nitroProfileResult && window.nitroProfileResult({payload})"));
            }
            Event::DeviceEvent { event: DeviceEvent::MouseMotion { delta, .. }, .. } => {
                if let Some(sw) = stream_win.as_mut() { sw.captured_mouse_motion(delta.0, delta.1); }
            }
            Event::MainEventsCleared => {
                if let Some(sw) = stream_win.as_mut() {
                    if let Some(st) = sw.keyboard.tick(Instant::now()) {
                        if let Some(ctrl) = ctrl_exit.lock().unwrap().as_ref() { ctrl.set_state(st); }
                    }
                    *control_flow = sw.keyboard.next_deadline().map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
                }
            }
            Event::UserEvent(UiEvent::ShowMainWindow) => window.set_visible(true),
            Event::UserEvent(UiEvent::OpenStreamWindow {
                width,
                height,
                title,
                sharpness,
            }) => {
                if stream_win.is_none() {
                    let (frame_on, spec) = active_frame_overlay();
                    log_line(&format!(
                        "Abriendo ventana DX12 ({width}x{height}, frame_on={frame_on}, has_overlay={})",
                        spec.is_some()
                    ));
                    match stream_window::StreamWindow::open(
                        target,
                        &title,
                        width,
                        height,
                        sharpness,
                        frame_on,
                        spec.as_ref(),
                        make_icon(),
                    ) {
                        Ok(sw) => {
                            log_line("Ventana DX12 abierta correctamente.");
                            stream_win = Some(sw);
                        }
                        Err(e) => {
                            log_line(&format!("Error abriendo ventana DX12: {e}"));
                            let j = session_json("error", &e, "", false, 0);
                            let _ = webview.evaluate_script(&format!("showSession({j})"));
                        }
                    }
                }
            }
            Event::UserEvent(UiEvent::StreamVideoFrame(frame)) => {
                let prev = q_frames_exit.load(Ordering::Relaxed);
                if prev > 0 {
                    q_frames_exit.fetch_sub(1, Ordering::SeqCst);
                }
                if let Some(ref mut sw) = stream_win {
                    sw.push_nv12(&frame);
                }
            }
            Event::UserEvent(UiEvent::StreamStats(stats)) => {
                if let Some(ref mut sw) = stream_win {
                    sw.apply_stats(stats);
                }
            }
            Event::UserEvent(UiEvent::RefreshStreamFrame) => {
                if let Some(ref mut sw) = stream_win {
                    let (on, spec) = active_frame_overlay();
                    sw.set_frame_overlay(spec.as_ref(), on);
                }
            }
            Event::UserEvent(UiEvent::FocusStreamWindow) => {
                if let Some(ref sw) = stream_win {
                    sw.window.set_focus();
                }
            }
            Event::UserEvent(UiEvent::ToggleStreamFullscreen) => {
                if let Some(ref mut sw) = stream_win {
                    sw.toggle_fullscreen();
                }
            }
            Event::UserEvent(UiEvent::ToggleStreamFrame) => {
                if let Some(ref mut sw) = stream_win {
                    let on = sw.toggle_frame();
                    if sw.window.fullscreen().is_none() {
                        set_key("frame-on", if on { "1" } else { "0" });
                    }
                }
            }
            Event::UserEvent(UiEvent::CloseStreamWindow) => {
                stream_win = None;
                q_frames_exit.store(0, Ordering::SeqCst);
            }
            Event::UserEvent(UiEvent::Consoles(j)) => {
                let _ = webview.evaluate_script(&format!("showConsoles({j})"));
            }
            Event::UserEvent(UiEvent::Wakeup(ip, r)) => {
                let (ok, code, label, msg) = match r {
                    Ok((c, l, m)) => (true, c, l, m),
                    Err(m) => (false, "620 Server Standby".to_string(), "En reposo".to_string(), m),
                };
                let _ = webview.evaluate_script(&format!(
                    "wakeupDone(\"{}\",{ok},\"{}\",\"{}\",\"{}\")",
                    js_str(&ip),
                    js_str(&code),
                    js_str(&label),
                    js_str(&msg)
                ));
            }
            Event::UserEvent(UiEvent::SessionUpdate(j)) => {
                let _ = webview.evaluate_script(&format!("showSession({j})"));
            }
            Event::UserEvent(UiEvent::UpdateCheck(j)) => {
                let _ = webview.evaluate_script(&format!("showUpdates({j})"));
            }
            Event::UserEvent(UiEvent::UpdateProgress(done, total)) => {
                let _ = webview.evaluate_script(&format!("updateProgress({done},{total})"));
            }
            Event::UserEvent(UiEvent::UpdateDownloaded(r)) => match r {
                Ok(path) => {
                    let _ = webview.evaluate_script(&format!("updateDownloaded(true,\"{}\")", js_str(&path)));
                }
                Err(e) => {
                    let _ = webview.evaluate_script(&format!("updateDownloaded(false,\"{}\")", js_str(&e)));
                }
            },
            Event::UserEvent(UiEvent::QuitForUpdate) => {
                stop_active_session(&sess_exit, &stream_stop_exit, &ctrl_exit);
                stream_win = None;
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UiEvent::Fs) => {
                let on = window.fullscreen().is_some();
                window.set_fullscreen(if on {
                    None
                } else {
                    Some(Fullscreen::Borderless(None))
                });
                let _ = webview.evaluate_script(&format!("fsState({})", !on));
            }
            Event::UserEvent(UiEvent::PackImg(args)) => {
                let _ = webview.evaluate_script(&format!("packImg({args})"));
            }
            Event::UserEvent(UiEvent::Packs(j)) => {
                let _ = webview.evaluate_script(&format!("showPacks({j})"));
            }
            Event::UserEvent(UiEvent::Imported(r)) => {
                let (ok, txt) = match r {
                    Ok(t) => (true, t),
                    Err(t) => (false, t),
                };
                let _ = webview.evaluate_script(&format!("importDone({ok},\"{}\")", js_str(&txt)));
            }
            Event::UserEvent(UiEvent::LocalWps(j)) => {
                let _ = webview.evaluate_script(&format!("showLocalWps({j})"));
            }
            Event::UserEvent(UiEvent::WpThumb(idx, d)) => {
                let _ = webview.evaluate_script(&format!("setWpThumb({idx},\"{}\")", js_str(&d)));
            }
            Event::UserEvent(UiEvent::WpSearch(j)) => {
                let _ = webview.evaluate_script(&format!("showOnlineWps({j})"));
            }
            Event::UserEvent(UiEvent::OnlineBg(r)) => match r {
                Ok(d) => {
                    let _ = webview.evaluate_script(&format!("applyOnlineBg(\"{}\")", js_str(&d)));
                }
                Err(e) => {
                    let _ = webview.evaluate_script(&format!("wpError(\"{}\")", js_str(&e)));
                }
            },
            Event::UserEvent(UiEvent::LocalBg(r)) => match r {
                Ok(d) => {
                    let _ = webview.evaluate_script(&format!("applyLocalBg(\"{}\")", js_str(&d)));
                }
                Err(e) => {
                    let _ = webview.evaluate_script(&format!("wpLocalError(\"{}\")", js_str(&e)));
                }
            },
            Event::UserEvent(UiEvent::Reg(r)) => {
                let (ok, txt) = match r {
                    Ok(n) => (true, format!("Consola vinculada: {n}")),
                    Err(e) => (false, e),
                };
                let _ = webview.evaluate_script(&format!("regDone({ok},\"{}\")", js_str(&txt)));
            }
            Event::UserEvent(UiEvent::Bg(d)) => {
                let _ = webview.evaluate_script(&format!("applyBg(\"{}\")", js_str(&d)));
            }
            Event::UserEvent(UiEvent::ThemeCatalog(j)) => {
                let _ = webview.evaluate_script(&format!("showThemeCatalog({j})"));
            }
            Event::UserEvent(UiEvent::ThemeWp(id, d)) => {
                let _ = webview.evaluate_script(&format!(
                    "setThemeWp(\"{}\",\"{}\")",
                    js_str(&id),
                    js_str(&d)
                ));
            }
            Event::UserEvent(UiEvent::ThemeWpErr(id, msg)) => {
                let _ = webview.evaluate_script(&format!(
                    "setThemeWpErr(\"{}\",\"{}\")",
                    js_str(&id),
                    js_str(&msg)
                ));
            }
            Event::UserEvent(UiEvent::ThemeDlStatus(msg)) => {
                let _ = webview.evaluate_script(&format!("themeDlStatus(\"{}\")", js_str(&msg)));
            }
            Event::UserEvent(UiEvent::Login) => {
                let _ = webview.load_url(&login_url());
            }
            Event::UserEvent(UiEvent::Code(code)) => {
                let _ = webview.load_html(&render("cuenta", Some("Obteniendo tu Account-ID...")));
                let p = proxy.clone();
                std::thread::spawn(move || {
                    let _ = p.send_event(UiEvent::Done(fetch_account_id(&code)));
                });
            }
            Event::UserEvent(UiEvent::Done(result)) => {
                let html = match result {
                    Ok(id) => {
                        set_key("account", &id);
                        render("cuenta", None)
                    }
                    Err(e) => render("cuenta", Some(&format!("No se pudo obtener el ID: {e}"))),
                };
                let _ = webview.load_html(&html);
            }
            Event::RedrawRequested(window_id) => {
                if stream_win.as_ref().map(|s| s.id()) == Some(window_id) {
                    if let Some(ref mut sw) = stream_win {
                        sw.render();
                    }
                }
            }
            Event::WindowEvent {
                window_id,
                event,
                ..
            } => {
                if stream_win.as_ref().map(|s| s.id()) == Some(window_id) {
                    match event {
                        WindowEvent::Resized(sz) => {
                            if let Some(ref mut sw) = stream_win {
                                sw.resize(sz.width, sz.height);
                            }
                        }
                        WindowEvent::MouseWheel { delta, .. } => {
                            let vertical = match delta {
                                MouseScrollDelta::LineDelta(_, y) => f64::from(y),
                                MouseScrollDelta::PixelDelta(p) => p.y,
                                _ => 0.0,
                            };
                            if vertical != 0.0 {
                                if let Some(sw) = stream_win.as_mut() {
                                    if let Some(st) = sw.keyboard.wheel(vertical > 0.0, Instant::now()) {
                                        if let Some(ctrl) = ctrl_exit.lock().unwrap().as_ref() { ctrl.set_state(st); }
                                    }
                                }
                            }
                        }
                        WindowEvent::MouseInput { state, button: MouseButton::Right, .. } => {
                            if let Some(sw) = stream_win.as_mut() {
                                let st = sw.keyboard.handle_secondary_mouse(state);
                                if let Some(ctrl) = ctrl_exit.lock().unwrap().as_ref() { ctrl.set_state(st); }
                            }
                        }
                        WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                            if let Some(ref mut sw) = stream_win {
                                let st = sw.keyboard.handle_primary_mouse(state);
                                if let Some(ctrl) = ctrl_exit.lock().unwrap().as_ref() {
                                    ctrl.set_state(st);
                                }
                            }
                        }
                        WindowEvent::Focused(false) => {
                            if let Some(st) = stream_win.as_mut().and_then(|sw| sw.release_profile_input()) {
                                if let Some(ctrl) = ctrl_exit.lock().unwrap().as_ref() {
                                    ctrl.set_state(st);
                                }
                            }
                        }
                        WindowEvent::KeyboardInput { event: kev, .. } => {
                            if let Some(ref mut sw) = stream_win {
                                match sw.keyboard.handle_key(kev.physical_key, kev.state) {
                                    stream_window::StreamKeyAction::ToggleMouseCapture => {
                                        if let Some(st) = sw.toggle_mouse_capture() {
                                            if let Some(ctrl) = ctrl_exit.lock().unwrap().as_ref() { ctrl.set_state(st); }
                                        }
                                    }
                                    stream_window::StreamKeyAction::OpenInputProfiles => {
                                        if let Some(st) = sw.release_profile_input() {
                                            if let Some(ctrl) = ctrl_exit.lock().unwrap().as_ref() { ctrl.set_state(st); }
                                        }
                                        window.set_visible(true);
                                        window.set_focus();
                                        let _ = webview.evaluate_script("window.openInputProfiles && window.openInputProfiles()");
                                    }
                                    stream_window::StreamKeyAction::ToggleStats => {
                                        sw.toggle_stats();
                                    }
                                    stream_window::StreamKeyAction::CycleFrame(direction) => {
                                        let _ = webview.evaluate_script(&format!("cycleFrame({direction})"));
                                    }
                                    stream_window::StreamKeyAction::ToggleFrame => {
                                        let on = sw.toggle_frame();
                                        if sw.window.fullscreen().is_none() {
                                            set_key("frame-on", if on { "1" } else { "0" });
                                        }
                                    }
                                    stream_window::StreamKeyAction::ToggleFullscreen => {
                                        sw.toggle_fullscreen();
                                    }
                                    stream_window::StreamKeyAction::ControllerChanged(st) => {
                                        if let Some(ctrl) = ctrl_exit.lock().unwrap().as_ref() {
                                            ctrl.set_state(st);
                                        }
                                    }
                                }
                            }
                        }
                        WindowEvent::CloseRequested => {
                            stop_active_session(&sess_exit, &stream_stop_exit, &ctrl_exit);
                            stream_win = None;
                            q_frames_exit.store(0, Ordering::SeqCst);
                            let j = session_json("idle", "Ventana de streaming cerrada.", "", false, 0);
                            let _ = webview.evaluate_script(&format!("showSession({j})"));
                        }
                        _ => {}
                    }
                } else if window_id == main_window_id {
                    if matches!(event, WindowEvent::CloseRequested) {
                        stop_active_session(&sess_exit, &stream_stop_exit, &ctrl_exit);
                        stream_win = None;
                        *control_flow = ControlFlow::Exit;
                    }
                }
            }
            _ => (),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dhcp_resuelve_consola_por_host_id_cuando_cambia_ip() {
        let cfg_txt = "\
account=test
console-192.168.0.23=ps5|9047483B3DE1|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb|3
";
        let (val, mac) = lookup_saved_console_entry(cfg_txt, "192.168.0.33", Some("9047483b3de1"))
            .expect("Debe encontrar la PS5 por host_id aunque cambie su IP por DHCP");
        assert!(val.starts_with("ps5|9047483B3DE1|"));
        assert_eq!(mac.as_deref(), Some("9047483b3de1"));

        let cfg_with_id = format!("{cfg_txt}console-id-9047483b3de1={val}\n");
        let (val2, _) = lookup_saved_console_entry(&cfg_with_id, "192.168.0.99", Some("9047483B3DE1"))
            .expect("Debe resolver directamente por console-id");
        assert_eq!(val2, val);
    }

    #[test]
    #[ignore = "requiere PS5 real vinculada en LAN"]
    fn ps5_en_vivo_decodifica_nv12_real() {
        let extra = saved_console_ips();
        let list = scan_lan_with_targets(Duration::from_secs(3), &extra);
        let dev = list.into_iter().next().expect("Debe haber PS5 en LAN");
        let saved = find_saved_console(&dev.ip, Some(&dev.console.host_id))
            .expect("La PS5 debe estar vinculada");
        let parts: Vec<&str> = saved.split('|').collect();
        let is_ps5 = parts[0] == "ps5";
        let reg_b: [u8; 16] = hex_decode(parts[2]).unwrap().try_into().unwrap();
        let key_b: [u8; 16] = hex_decode(parts[3]).unwrap().try_into().unwrap();
        if dev.console.state == ConsoleState::Standby {
            let gen = if is_ps5 { Generation::Ps5 } else { Generation::Ps4 };
            let cred = user_credential_from_regist_key(&reg_b).unwrap();
            let _ = wakeup(&dev.ip, gen, cred);
            std::thread::sleep(Duration::from_secs(2));
        }
        let cfg = SessionConfig::new(&dev.ip, is_ps5, reg_b, key_b);
        let sess = PlayStationBackend.start_session(&cfg).expect("Ctrl debe conectar");
        let mut takion = sess.start_takion_stream(None).expect("Takion debe conectar");
        let t0 = Instant::now();
        let mut dec: Option<video_decoder::MfVideoDecoder> = None;
        let mut hdr: Option<Vec<u8>> = None;
        let mut sent_hdr = false;
        let mut nv12_ok = 0u32;
        while t0.elapsed() < Duration::from_secs(4) && nv12_ok < 15 {
            if let Ok(ev) = takion.events.recv_timeout(Duration::from_millis(100)) {
                match ev {
                    StreamEvent::VideoConfig { width, height, codec, header_annex_b, .. } => {
                        dec = Some(video_decoder::MfVideoDecoder::new(codec, width, height).unwrap());
                        if !header_annex_b.is_empty() {
                            let _ = dec.as_mut().unwrap().decode_annex_b(&header_annex_b);
                            hdr = Some(header_annex_b);
                        }
                    }
                    StreamEvent::VideoFrame { is_keyframe, annex_b, .. } => {
                        if let Some(ref mut d) = dec {
                            let frames = if is_keyframe && !sent_hdr {
                                sent_hdr = true;
                                if let Some(ref h) = hdr {
                                    let mut comb = h.clone();
                                    comb.extend_from_slice(&annex_b);
                                    d.decode_annex_b(&comb).unwrap()
                                } else {
                                    d.decode_annex_b(&annex_b).unwrap()
                                }
                            } else {
                                d.decode_annex_b(&annex_b).unwrap()
                            };
                            for f in frames {
                                if nv12_ok == 0 {
                                    let w = f.width as usize;
                                    let h = f.height as usize;
                                    if w % 2 == 0 && h % 2 == 0 && f.y_plane.len() >= w*h && f.uv_plane.len() >= w*h/2 {
                                        let mut rgb = Vec::with_capacity(w*h*3);
                                        for row in 0..h {
                                            for col in 0..w {
                                                let y = (f.y_plane[row*w+col] as f32 - 16.0)*1.164;
                                                let i = (row/2)*w + (col/2)*2;
                                                let u = f.uv_plane[i] as f32 - 128.0;
                                                let v = f.uv_plane[i+1] as f32 - 128.0;
                                                rgb.extend_from_slice(&[(y+1.793*v).clamp(0.0,255.0) as u8,(y-0.213*u-0.533*v).clamp(0.0,255.0) as u8,(y+2.112*u).clamp(0.0,255.0) as u8]);
                                            }
                                        }
                                        let path = nitro_dir().unwrap().join("ps5-test-capture.png");
                                        image::save_buffer(path, &rgb, f.width, f.height, image::ColorType::Rgb8).expect("Guardar captura");
                                        println!("CAPTURA REAL GUARDADA");
                                    }
                                    let non_black = f.y_plane.iter().any(|&p| p > 20);
                                    println!("PRIMER FRAME NV12 DECODIFICADO: {}x{} (contenido_visible={non_black})", f.width, f.height);
                                }
                                nv12_ok += 1;
                            }
                        }
                    }
                    StreamEvent::Error(e) => panic!("Error Takion en vivo: {e}"),
                    _ => {}
                }
            }
        }
        takion.stop();
        println!("TOTAL FRAMES NV12 DECODIFICADOS DESDE PS5: {nv12_ok}");
        assert!(nv12_ok >= 5, "Deben decodificarse frames NV12 reales desde la PS5");
    }

    #[test]
    #[ignore = "requiere PS5 real vinculada en LAN"]
    fn ps5_en_vivo_abre_ventana_dx12_y_renderiza() {
        use tao::platform::run_return::EventLoopExtRunReturn;
        use tao::platform::windows::EventLoopBuilderExtWindows;

        let extra = saved_console_ips();
        let list = scan_lan_with_targets(Duration::from_secs(3), &extra);
        let dev = list.into_iter().next().expect("Debe haber PS5 en LAN");
        let saved = find_saved_console(&dev.ip, Some(&dev.console.host_id))
            .expect("La PS5 debe estar vinculada");
        let parts: Vec<&str> = saved.split('|').collect();
        let is_ps5 = parts[0] == "ps5";
        let reg_b: [u8; 16] = hex_decode(parts[2]).unwrap().try_into().unwrap();
        let key_b: [u8; 16] = hex_decode(parts[3]).unwrap().try_into().unwrap();
        if dev.console.state == ConsoleState::Standby {
            let gen = if is_ps5 { Generation::Ps5 } else { Generation::Ps4 };
            let cred = user_credential_from_regist_key(&reg_b).unwrap();
            let _ = wakeup(&dev.ip, gen, cred);
            std::thread::sleep(Duration::from_secs(2));
        }
        let cfg = SessionConfig::new(&dev.ip, is_ps5, reg_b, key_b);
        let sess = PlayStationBackend.start_session(&cfg).expect("Ctrl debe conectar");
        let takion = sess.start_takion_stream(None).expect("Takion debe conectar");

        let mut builder = EventLoopBuilder::<UiEvent>::with_user_event();
        builder.with_any_thread(true);
        let mut el = builder.build();
        let proxy = el.create_proxy();

        let _launcher = WindowBuilder::new()
            .with_title("Test Launcher")
            .with_maximized(true)
            .build(&el)
            .unwrap();

        let (frame_on, spec) = active_frame_overlay();
        let mut sw = stream_window::StreamWindow::open(
            &el,
            "NitroPlay DX12 Live Test",
            1920,
            1080,
            sharpness_from_config(),
            frame_on,
            spec.as_ref(),
            make_icon(),
        )
        .expect("StreamWindow DX12 debe abrir");

        let stop = Arc::new(AtomicBool::new(false));
        let ctrl_slot = Arc::new(Mutex::new(None));
        let qf = Arc::new(AtomicUsize::new(0));
        spawn_takion_worker(takion, cfg, "test".into(), proxy, Arc::clone(&stop), ctrl_slot, qf);

        let started = Instant::now();
        let mut rendered = 0u32;
        el.run_return(|event, _, cf| {
            *cf = ControlFlow::Poll;
            match event {
                Event::UserEvent(UiEvent::StreamVideoFrame(f)) => {
                    sw.push_nv12(&f);
                    rendered += 1;
                    if rendered >= 20 || started.elapsed() > Duration::from_secs(4) {
                        stop.store(true, Ordering::SeqCst);
                        *cf = ControlFlow::Exit;
                    }
                }
                Event::UserEvent(UiEvent::CloseStreamWindow) => {
                    *cf = ControlFlow::Exit;
                }
                _ => {
                    if started.elapsed() > Duration::from_secs(5) {
                        stop.store(true, Ordering::SeqCst);
                        *cf = ControlFlow::Exit;
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            }
        });
        println!("VENTANA DX12 RENDERIZO FRAMES REALES DE PS5: {rendered}");
        assert!(rendered >= 10, "La ventana DX12 debe presentar >= 10 frames reales de PS5");
    }
}
