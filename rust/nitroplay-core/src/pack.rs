//! Importador y cargador de packs/carpetas de temas y marcos de NitroPlay.
//!
//! Formatos aceptados (tanto en `.zip` como en carpeta local, ej. `C:\Users\David\Downloads\temas`):
//! - `marcos/<id>/frame.{png,jpg,jpeg,webp}` + `theme.json` (y `wallpaper.*` opcional).
//! - `temas/<id>/frame.{png,jpg,jpeg,webp}` + `theme.json` (y `wallpaper.*` opcional, Mega Pack).
//! - `<id>/frame.{png,jpg,jpeg,webp}` + `theme.json` (carpeta ya instalada en `%APPDATA%\NitroPlay\temas`).
//! - Imagenes `.jpg`/`.jpeg`/`.png`/`.webp` directamente en la raíz: son marcos con centro negro (se instalan en `temas/<slug>/`).
//! - Fondos dentro de `fondos/<archivo>` en un `.zip`: se instalan en `fondos/`.
//!
//! La carpeta `originales/` (respaldo) y ficheros auxiliares (`README.txt`, `catalog.json`) se ignoran siempre.

use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
};

/// El id de un pack es el nombre de su carpeta: solo letras, numeros, `-` y `_` (maximo 40).
pub fn valid_pack_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Limites para no dejarse engañar por un zip malicioso (bombas de descompresion, miles de entradas).
const MAX_JSON_BYTES: u64 = 64 * 1024;
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 2000;

#[derive(Debug, Deserialize)]
pub struct Catalog {
    pub pack: String,
    pub version: String,
    #[serde(default)]
    pub count: usize,
    pub themes: Vec<CatalogEntry>,
}

#[derive(Debug, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub name: String,
    pub system: String,
    #[serde(default)]
    pub accent_color: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct RectPx {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// `theme.json` tal cual lo escribe el pack. Los campos extra se ignoran.
#[derive(Debug, Clone, Deserialize)]
pub struct ThemeJson {
    pub id: String,
    pub name: String,
    pub system: String,
    #[serde(default)]
    pub frame: Option<String>,
    #[serde(default)]
    pub wallpaper: Option<String>,
    #[serde(default)]
    pub accent_color: Option<String>,
    #[serde(default)]
    pub accent_rgb: Option<[u8; 3]>,
    #[serde(default)]
    pub viewport_rect: Option<RectF>,
    #[serde(default)]
    pub viewport_px: Option<RectPx>,
    #[serde(default)]
    pub resolution: Option<[u32; 2]>,
}

/// Tema ya validado: lo que la interfaz puede usar sin volver a comprobar nada.
#[derive(Debug, Clone, PartialEq)]
pub struct ThemeMeta {
    pub id: String,
    pub name: String,
    pub system: String,
    pub accent_rgb: Option<[u8; 3]>,
    /// Rectangulo del video en fracciones 0..1 del marco. `None` = se detecta del centro negro o ocupa todo.
    pub viewport: Option<RectF>,
}

/// Marco localizado en disco listo para cargarse en la interfaz.
#[derive(Debug, Clone, PartialEq)]
pub struct InstalledTheme {
    pub meta: ThemeMeta,
    pub frame_path: PathBuf,
    pub wallpaper_path: Option<PathBuf>,
}

#[derive(Debug, Default, PartialEq)]
pub struct ImportReport {
    /// Marcos nuevos instalados.
    pub imported: Vec<String>,
    /// Marcos que ya existian y a los que se ha añadido un fondo.
    pub merged_wallpaper: Vec<String>,
    /// Fondos importados a `fondos/`.
    pub imported_wallpapers: Vec<String>,
    /// (id o ruta, motivo) de lo que no se ha instalado.
    pub skipped: Vec<(String, String)>,
}

pub fn parse_catalog(text: &str) -> Result<Catalog, String> {
    serde_json::from_str(text).map_err(|e| format!("catalog.json: {e}"))
}

fn parse_hex(hex: &str) -> Option<[u8; 3]> {
    if hex.len() != 7 || !hex.starts_with('#') || !hex[1..].chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some([
        u8::from_str_radix(&hex[1..3], 16).ok()?,
        u8::from_str_radix(&hex[3..5], 16).ok()?,
        u8::from_str_radix(&hex[5..7], 16).ok()?,
    ])
}

/// Valida un `theme.json`. Rechaza datos inconsistentes en vez de adivinarlos.
pub fn validate_theme(t: &ThemeJson) -> Result<ThemeMeta, String> {
    if !valid_pack_id(&t.id) {
        return Err(format!("id invalido: {}", t.id));
    }
    let system = t.system.trim().to_ascii_lowercase().replace(' ', "-");
    if system.is_empty()
        || system.len() > 24
        || !system.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("system invalido".into());
    }
    let name: String = t
        .name
        .chars()
        .filter(|c| c.is_alphanumeric() || " .-_()':!&+/,".contains(*c))
        .take(80)
        .collect();
    if name.trim().is_empty() {
        return Err("name vacio".into());
    }

    let mut accent_rgb = t.accent_rgb;
    if let Some(hex) = &t.accent_color {
        let rgb = parse_hex(hex).ok_or_else(|| format!("accent_color invalido: {hex}"))?;
        if let Some(declared) = t.accent_rgb {
            if declared != rgb {
                return Err("accent_rgb no coincide con accent_color".into());
            }
        }
        accent_rgb = Some(rgb);
    }

    let viewport = match t.viewport_rect {
        None => None,
        Some(r) => {
            let finite = [r.x, r.y, r.w, r.h].iter().all(|v| v.is_finite());
            let inside = r.x >= 0.0
                && r.y >= 0.0
                && r.w > 0.0
                && r.h > 0.0
                && r.x + r.w <= 1.0 + 1e-4
                && r.y + r.h <= 1.0 + 1e-4;
            if !finite || !inside {
                return Err("viewport_rect fuera de 0..1".into());
            }
            Some(r)
        }
    };

    if let Some(res) = t.resolution {
        if res[0] == 0 || res[1] == 0 {
            return Err("resolution invalida".into());
        }
    }
    if let (Some(r), Some(px), Some(res)) = (t.viewport_rect, t.viewport_px, t.resolution) {
        let (rw, rh) = (res[0] as f32, res[1] as f32);
        let close = |a: f32, b: f32| (a - b).abs() <= 2.0;
        let ok = close(r.x * rw, px.x as f32)
            && close(r.y * rh, px.y as f32)
            && close(r.w * rw, px.w as f32)
            && close(r.h * rh, px.h as f32);
        if !ok {
            return Err("viewport_px no coincide con viewport_rect y resolution".into());
        }
    }

    Ok(ThemeMeta { id: t.id.clone(), name, system, accent_rgb, viewport })
}

pub fn is_ignored_dir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("originales")
        || name.eq_ignore_ascii_case(".git")
        || name.eq_ignore_ascii_case("__MACOSX")
}

fn is_image_ext(ext: &str) -> bool {
    matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp")
}

fn is_frame_filename(name: &str) -> bool {
    match name.rsplit_once('.') {
        Some((stem, ext)) => stem.eq_ignore_ascii_case("frame") && is_image_ext(ext),
        None => false,
    }
}

fn is_wallpaper(name: &str) -> bool {
    match name.rsplit_once('.') {
        Some(("wallpaper", ext)) => is_image_ext(ext),
        _ => false,
    }
}

fn is_root_image_name(name: &str) -> bool {
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        return false;
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) => !stem.is_empty() && is_image_ext(ext),
        None => false,
    }
}

/// Convierte un nombre de archivo (ej. `"PS1 Clásico.png"`, `"God of War.jpg"`) en un `id` valido (`"ps1-clasico"`, `"god-of-war"`).
pub fn slug_id_from_filename(name: &str) -> String {
    let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in stem.chars() {
        let mapped = match ch {
            'á' | 'à' | 'ä' | 'â' | 'Á' | 'À' | 'Ä' | 'Â' => Some('a'),
            'é' | 'è' | 'ë' | 'ê' | 'É' | 'È' | 'Ë' | 'Ê' => Some('e'),
            'í' | 'ì' | 'ï' | 'î' | 'Í' | 'Ì' | 'Ï' | 'Î' => Some('i'),
            'ó' | 'ò' | 'ö' | 'ô' | 'Ó' | 'Ò' | 'Ö' | 'Ô' => Some('o'),
            'ú' | 'ù' | 'ü' | 'û' | 'Ú' | 'Ù' | 'Ü' | 'Û' => Some('u'),
            'ñ' | 'Ñ' => Some('n'),
            'ç' | 'Ç' => Some('c'),
            c if c.is_ascii_alphanumeric() => Some(c.to_ascii_lowercase()),
            _ => None,
        };
        if let Some(c) = mapped {
            slug.push(c);
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.len() > 40 {
        slug.truncate(40);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    if slug.is_empty() {
        "marco".into()
    } else {
        slug
    }
}

fn root_frame_metadata(id: &str, file_name: &str) -> (String, &'static str, &'static str) {
    let stem = file_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(file_name)
        .replace('_', " ")
        .trim()
        .to_string();
    let name = if stem.is_empty() { id.to_string() } else { stem };
    let (system, accent) = match id {
        "god-of-war" => ("ps5", "#E0432F"),
        "spider-man" => ("ps5", "#E11D48"),
        "ghost-of-tsushima" => ("ps5", "#D9534F"),
        "horizon" => ("ps5", "#0EA5E9"),
        "crash" => ("ps4", "#F97316"),
        "the-last-of-us" => ("ps5", "#74B838"),
        "elden-ring" => ("ps5", "#D4A646"),
        "tears-of-the-kingdom" => ("switch", "#10B981"),
        "ps1-clasico" => ("retro", "#4C8BF5"),
        "bloodborne" => ("ps4", "#991B1B"),
        "super-mario" => ("switch", "#E52521"),
        _ => ("ps5", "#3D7BFF"),
    };
    (name, system, accent)
}

fn root_frame_theme_json_bytes(id: &str, file_name: &str, frame_ext: &str) -> Vec<u8> {
    let (name, system, accent) = root_frame_metadata(id, file_name);
    let json = serde_json::json!({
        "id": id,
        "name": name,
        "system": system,
        "frame": format!("frame.{frame_ext}"),
        "accent_color": accent,
    });
    json.to_string().into_bytes()
}

fn extract<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, idx: usize, max: u64) -> Result<Vec<u8>, String> {
    let f = zip.by_index(idx).map_err(|e| e.to_string())?;
    let name = f.name().to_string();
    if f.size() > max {
        return Err(format!("{name} supera el limite de tamaño"));
    }
    let mut buf = Vec::new();
    f.take(max + 1).read_to_end(&mut buf).map_err(|e| format!("{name}: {e}"))?;
    if buf.len() as u64 > max {
        return Err(format!("{name} supera el limite de tamaño"));
    }
    Ok(buf)
}

fn read_capped(path: &Path, max: u64) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > max {
        return Err(format!("{} supera el limite de tamaño", path.display()));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > max {
        return Err(format!("{} supera el limite de tamaño", path.display()));
    }
    Ok(bytes)
}

enum Installed {
    New,
    Merged,
}

fn install_theme_parts(
    id: &str,
    json_bytes: Option<Vec<u8>>,
    frame: Option<(String, Vec<u8>)>,
    wall: Option<(String, Vec<u8>)>,
    dest: &Path,
) -> Result<Installed, String> {
    if !valid_pack_id(id) {
        return Err("id de carpeta invalido".into());
    }
    let theme_dir = dest.join("temas").join(id);
    let existed = theme_dir.join("theme.json").is_file();
    if json_bytes.is_none() && !existed {
        return Err("falta theme.json".into());
    }
    if frame.is_none() && !existed {
        return Err("falta frame".into());
    }

    // Validar todo antes de escribir nada: un tema a medias es peor que un tema descartado.
    let theme_json = match json_bytes {
        Some(bytes) => {
            let text = String::from_utf8(bytes).map_err(|_| "theme.json no es UTF-8".to_string())?;
            let parsed: ThemeJson = serde_json::from_str(&text).map_err(|e| format!("theme.json: {e}"))?;
            if parsed.id != id {
                return Err(format!("theme.json dice id '{}' pero la carpeta es '{id}'", parsed.id));
            }
            validate_theme(&parsed)?;
            Some(text)
        }
        None => None,
    };

    std::fs::create_dir_all(&theme_dir).map_err(|e| e.to_string())?;
    if let Some(text) = theme_json {
        std::fs::write(theme_dir.join("theme.json"), text).map_err(|e| e.to_string())?;
    }
    if let Some((fname, bytes)) = frame {
        let ext = fname
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .filter(|e| is_image_ext(e))
            .unwrap_or_else(|| "png".into());
        if let Ok(rd) = std::fs::read_dir(&theme_dir) {
            for e in rd.flatten() {
                if is_frame_filename(&e.file_name().to_string_lossy()) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        std::fs::write(theme_dir.join(format!("frame.{ext}")), bytes).map_err(|e| e.to_string())?;
    }
    if let Some((name, bytes)) = wall {
        let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        if let Ok(rd) = std::fs::read_dir(&theme_dir) {
            for e in rd.flatten() {
                if is_wallpaper(&e.file_name().to_string_lossy()) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        std::fs::write(theme_dir.join(format!("wallpaper.{ext}")), bytes).map_err(|e| e.to_string())?;
    }
    Ok(if existed { Installed::Merged } else { Installed::New })
}

fn install_theme<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    id: &str,
    entries: &[(String, usize)],
    dest: &Path,
) -> Result<Installed, String> {
    let find = |want: &dyn Fn(&str) -> bool| entries.iter().find(|(n, _)| want(n)).map(|(n, i)| (n.clone(), *i));
    let json = find(&|n| n == "theme.json");
    let frame = find(&is_frame_filename);
    let wall = find(&is_wallpaper);

    let json_bytes = match &json {
        Some((_, idx)) => Some(extract(zip, *idx, MAX_JSON_BYTES)?),
        None => None,
    };
    let frame_bytes = match &frame {
        Some((name, idx)) => Some((name.clone(), extract(zip, *idx, MAX_IMAGE_BYTES)?)),
        None => None,
    };
    let wall_bytes = match &wall {
        Some((name, idx)) => Some((name.clone(), extract(zip, *idx, MAX_IMAGE_BYTES)?)),
        None => None,
    };
    install_theme_parts(id, json_bytes, frame_bytes, wall_bytes, dest)
}

fn install_custom_wallpaper(dest: &Path, file_name: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("archivo vacío".into());
    }
    let fondos_dir = dest.join("fondos");
    std::fs::create_dir_all(&fondos_dir).map_err(|e| e.to_string())?;
    std::fs::write(fondos_dir.join(file_name), bytes).map_err(|e| e.to_string())
}

/// Instala los marcos y fondos de un `.zip` en `dest` (normalmente `%APPDATA%\NitroPlay`).
/// - `temas/<id>/...` y `marcos/<id>/...`: se instalan en `dest/temas/<id>/`.
/// - Imagenes `.jpg`/`.jpeg`/`.png`/`.webp` sueltas en la raiz: se instalan como marcos en `dest/temas/<slug>/`.
/// - Imagenes dentro de `fondos/<archivo>`: se instalan en `dest/fondos/`.
/// - Ignora siempre `originales/`, `README.txt` y `catalog.json`.
pub fn import_zip<R: Read + Seek>(reader: R, dest: &Path) -> Result<ImportReport, String> {
    let mut zip = zip::ZipArchive::new(reader).map_err(|e| format!("zip no valido: {e}"))?;
    if zip.len() > MAX_ENTRIES {
        return Err(format!("el zip tiene demasiadas entradas ({})", zip.len()));
    }
    let mut report = ImportReport::default();
    let mut themes: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();
    let mut root_frames: Vec<(String, usize)> = Vec::new();
    let mut custom_wallpapers: Vec<(String, usize)> = Vec::new();
    for i in 0..zip.len() {
        let f = zip.by_index(i).map_err(|e| e.to_string())?;
        if f.is_dir() {
            continue;
        }
        let Some(path) = f.enclosed_name() else {
            report.skipped.push((f.name().to_string(), "ruta no segura".into()));
            continue;
        };
        let parts: Vec<String> = path.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        if parts.iter().any(|p| is_ignored_dir_name(p)) {
            continue;
        }
        if parts.len() == 3 && (parts[0] == "temas" || parts[0] == "marcos") {
            themes.entry(parts[1].clone()).or_default().push((parts[2].clone(), i));
        } else if parts.len() == 2 && parts[0] == "fondos" && is_root_image_name(&parts[1]) {
            custom_wallpapers.push((parts[1].clone(), i));
        } else if parts.len() == 1 && is_root_image_name(&parts[0]) {
            root_frames.push((parts[0].clone(), i));
        }
    }
    if themes.is_empty() && root_frames.is_empty() && custom_wallpapers.is_empty() {
        return Err("el zip no contiene marcos ni fondos válidos".into());
    }
    for (id, entries) in themes {
        match install_theme(&mut zip, &id, &entries, dest) {
            Ok(Installed::New) => report.imported.push(id),
            Ok(Installed::Merged) => report.merged_wallpaper.push(id),
            Err(motivo) => report.skipped.push((id, motivo)),
        }
    }
    for (name, idx) in root_frames {
        let id = slug_id_from_filename(&name);
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_else(|| "jpg".into());
        match extract(&mut zip, idx, MAX_IMAGE_BYTES).and_then(|bytes| {
            let json = root_frame_theme_json_bytes(&id, &name, &ext);
            install_theme_parts(&id, Some(json), Some((format!("frame.{ext}"), bytes)), None, dest)
        }) {
            Ok(Installed::New) => report.imported.push(id),
            Ok(Installed::Merged) => report.merged_wallpaper.push(id),
            Err(motivo) => report.skipped.push((name, motivo)),
        }
    }
    for (name, idx) in custom_wallpapers {
        match extract(&mut zip, idx, MAX_IMAGE_BYTES).and_then(|b| install_custom_wallpaper(dest, &name, &b)) {
            Ok(()) => report.imported_wallpapers.push(name),
            Err(motivo) => report.skipped.push((name, motivo)),
        }
    }
    Ok(report)
}

/// Igual que `import_zip`, pero si el `.zip` esta completamente vacio devuelve `Ok(ImportReport::default())`.
pub fn import_zip_optional<R: Read + Seek>(mut reader: R, dest: &Path) -> Result<ImportReport, String> {
    let zip = zip::ZipArchive::new(&mut reader).map_err(|e| format!("zip no valido: {e}"))?;
    if zip.is_empty() {
        return Ok(ImportReport::default());
    }
    drop(zip);
    reader.rewind().map_err(|e| e.to_string())?;
    import_zip(reader, dest)
}

/// Devuelve los nombres de archivo de las imagenes sueltas en la raiz de un `.zip`.
pub fn zip_root_image_names<R: Read + Seek>(reader: R) -> Vec<String> {
    let Ok(mut zip) = zip::ZipArchive::new(reader) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in 0..zip.len() {
        let Ok(f) = zip.by_index(i) else { continue };
        if f.is_dir() {
            continue;
        }
        let Some(path) = f.enclosed_name() else { continue };
        let parts: Vec<String> = path.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        if parts.len() == 1 && is_root_image_name(&parts[0]) {
            out.push(parts[0].clone());
        }
    }
    out
}

fn collect_theme_dirs(dir: &Path, out: &mut BTreeMap<String, PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_ignored_dir_name(&name) {
            continue;
        }
        out.entry(name).or_insert(path);
    }
}

fn find_frame_in_dir(dir: &Path) -> Option<PathBuf> {
    for fname in ["frame.png", "frame.jpg", "frame.jpeg", "frame.webp"] {
        let p = dir.join(fname);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn find_wallpaper_in_dir(dir: &Path) -> Option<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    entries.into_iter().map(|e| e.path()).find(|p| {
        p.is_file()
            && p.file_name()
                .map(|n| is_wallpaper(&n.to_string_lossy()))
                .unwrap_or(false)
    })
}

/// Importa una carpeta local con la estructura real de `temas/`:
/// - `marcos/<id>/frame.*` + `theme.json` (o `temas/<id>/...`, o `<id>/...`) -> `dest/temas/<id>/`
/// - Imagenes `.jpg`/`.jpeg`/`.png`/`.webp` directamente en la raiz de `src` -> marcos en `dest/temas/<slug>/`
/// - Ignora siempre `originales/` y ficheros auxiliares (`README.txt`, `catalog.json`).
pub fn import_folder(src: &Path, dest: &Path) -> Result<ImportReport, String> {
    if !src.is_dir() {
        return Err("la carpeta seleccionada no existe".into());
    }
    let mut report = ImportReport::default();
    let mut theme_dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut root_frames: Vec<(String, PathBuf)> = Vec::new();

    if src.join("marcos").is_dir() {
        collect_theme_dirs(&src.join("marcos"), &mut theme_dirs);
    }
    if src.join("temas").is_dir() {
        collect_theme_dirs(&src.join("temas"), &mut theme_dirs);
    }

    let mut root_entries: Vec<_> = std::fs::read_dir(src)
        .map_err(|e| format!("no se pudo leer la carpeta: {e}"))?
        .flatten()
        .collect();
    root_entries.sort_by_key(|e| e.file_name());

    for entry in root_entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if is_ignored_dir_name(&name)
                || name.eq_ignore_ascii_case("marcos")
                || name.eq_ignore_ascii_case("temas")
                || name.eq_ignore_ascii_case("fondos")
            {
                continue;
            }
            if path.join("theme.json").is_file() || find_frame_in_dir(&path).is_some() {
                theme_dirs.entry(name).or_insert(path);
            }
        } else if path.is_file() && is_root_image_name(&name) {
            root_frames.push((name, path));
        }
    }

    for (id, tdir) in theme_dirs {
        let json_path = tdir.join("theme.json");
        let frame_path = find_frame_in_dir(&tdir);
        let wall_path = find_wallpaper_in_dir(&tdir);

        let res = (|| {
            let json_bytes = if json_path.is_file() {
                Some(read_capped(&json_path, MAX_JSON_BYTES)?)
            } else {
                None
            };
            let frame_bytes = match &frame_path {
                Some(fp) => {
                    let fname = fp
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "frame.png".into());
                    Some((fname, read_capped(fp, MAX_IMAGE_BYTES)?))
                }
                None => None,
            };
            let wall_bytes = match &wall_path {
                Some(wp) => {
                    let fname = wp
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "wallpaper.png".into());
                    Some((fname, read_capped(wp, MAX_IMAGE_BYTES)?))
                }
                None => None,
            };
            install_theme_parts(&id, json_bytes, frame_bytes, wall_bytes, dest)
        })();

        match res {
            Ok(Installed::New) => report.imported.push(id),
            Ok(Installed::Merged) => report.merged_wallpaper.push(id),
            Err(motivo) => report.skipped.push((id, motivo)),
        }
    }

    for (name, path) in root_frames {
        let id = slug_id_from_filename(&name);
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_else(|| "jpg".into());
        let res = read_capped(&path, MAX_IMAGE_BYTES).and_then(|bytes| {
            let json = root_frame_theme_json_bytes(&id, &name, &ext);
            install_theme_parts(&id, Some(json), Some((format!("frame.{ext}"), bytes)), None, dest)
        });
        match res {
            Ok(Installed::New) => report.imported.push(id),
            Ok(Installed::Merged) => report.merged_wallpaper.push(id),
            Err(motivo) => report.skipped.push((name, motivo)),
        }
    }

    if report.imported.is_empty()
        && report.merged_wallpaper.is_empty()
        && report.imported_wallpapers.is_empty()
        && report.skipped.is_empty()
    {
        return Err("la carpeta no contiene marcos en marcos/<id>/ ni en la raíz (originales/ se ignora)".into());
    }

    Ok(report)
}

/// Escanea una carpeta de marcos/temas (`%APPDATA%\NitroPlay\temas` o una carpeta `temas/` con `marcos/<id>/` + marcos en la raiz),
/// devolviendo todos los marcos validados e ignorando `originales/`. Maximo 120 marcos.
pub fn scan_themes_dir(dir: &Path) -> Vec<InstalledTheme> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut candidates: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut root_frames: Vec<(String, PathBuf)> = Vec::new();
    if dir.join("marcos").is_dir() {
        collect_theme_dirs(&dir.join("marcos"), &mut candidates);
    }
    if dir.join("temas").is_dir() {
        collect_theme_dirs(&dir.join("temas"), &mut candidates);
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let id = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                if is_ignored_dir_name(&id)
                    || id.eq_ignore_ascii_case("marcos")
                    || id.eq_ignore_ascii_case("temas")
                    || id.eq_ignore_ascii_case("fondos")
                {
                    continue;
                }
                candidates.entry(id).or_insert(p);
            } else if p.is_file() && is_root_image_name(&id) {
                root_frames.push((id, p));
            }
        }
    }

    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (id, tdir) in candidates {
        if out.len() >= 120 {
            break;
        }
        if !valid_pack_id(&id) || seen.contains(&id) {
            continue;
        }
        let Some(frame_path) = find_frame_in_dir(&tdir) else { continue };
        let json_path = tdir.join("theme.json");
        if !json_path.is_file() {
            continue;
        }
        let Ok(json) = std::fs::read_to_string(&json_path) else { continue };
        let Ok(parsed) = serde_json::from_str::<ThemeJson>(&json) else { continue };
        if parsed.id != id {
            continue;
        }
        let Ok(meta) = validate_theme(&parsed) else { continue };
        seen.insert(id);
        out.push(InstalledTheme {
            meta,
            frame_path,
            wallpaper_path: find_wallpaper_in_dir(&tdir),
        });
    }
    for (name, frame_path) in root_frames {
        if out.len() >= 120 {
            break;
        }
        let id = slug_id_from_filename(&name);
        if !valid_pack_id(&id) || seen.contains(&id) {
            continue;
        }
        let (title, system, accent_hex) = root_frame_metadata(&id, &name);
        seen.insert(id.clone());
        out.push(InstalledTheme {
            meta: ThemeMeta {
                id,
                name: title,
                system: system.to_string(),
                accent_rgb: parse_hex(accent_hex),
                viewport: None,
            },
            frame_path,
            wallpaper_path: None,
        });
    }
    out
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExportReport {
    pub frames: usize,
    pub wallpapers: usize,
}

/// Empaqueta en un `.zip` todos los marcos instalados (`app_dir/temas/<id>/` -> `marcos/<id>/`)
/// y los fondos descargados o importados (`app_dir/fondos/` y, si se indica, `extra_fondos_dir` -> `fondos/`).
pub fn export_pack_zip_with_fondos<W: Write + Seek>(
    app_dir: &Path,
    extra_fondos_dir: Option<&Path>,
    writer: W,
) -> Result<ExportReport, String> {
    let temas_dir = app_dir.join("temas");
    let frames = if temas_dir.is_dir() {
        scan_themes_dir(&temas_dir)
    } else {
        Vec::new()
    };

    let mut fondos_map: BTreeMap<String, PathBuf> = BTreeMap::new();
    let app_fondos = app_dir.join("fondos");
    for dir in [Some(app_fondos.as_path()), extra_fondos_dir]
        .into_iter()
        .flatten()
    {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if !p.is_file() || is_ignored_dir_name(&name) || !is_root_image_name(&name) {
                    continue;
                }
                fondos_map.insert(name, p);
            }
        }
    }
    let wallpapers: Vec<(String, PathBuf)> = fondos_map.into_iter().collect();

    if frames.is_empty() && wallpapers.is_empty() {
        return Err("No hay marcos ni fondos descargados para exportar.".into());
    }

    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut zw = zip::ZipWriter::new(writer);
    let mut report = ExportReport::default();

    for theme in frames {
        let dir = theme.frame_path.parent().ok_or("Ruta de marco inválida")?;
        let base = format!("marcos/{}", theme.meta.id);
        let json_path = dir.join("theme.json");
        let frame_name = theme
            .frame_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("frame.png");
        let frame_bytes = std::fs::read(&theme.frame_path)
            .map_err(|e| format!("No se pudo leer {}: {e}", theme.frame_path.display()))?;
        let json_bytes = std::fs::read(&json_path)
            .map_err(|e| format!("No se pudo leer {}: {e}", json_path.display()))?;

        zw.start_file(format!("{base}/theme.json"), opts)
            .map_err(|e| e.to_string())?;
        zw.write_all(&json_bytes).map_err(|e| e.to_string())?;

        zw.start_file(format!("{base}/{frame_name}"), opts)
            .map_err(|e| e.to_string())?;
        zw.write_all(&frame_bytes).map_err(|e| e.to_string())?;

        if let Some(wp) = &theme.wallpaper_path {
            if let (Some(wp_name), Ok(wp_bytes)) =
                (wp.file_name().and_then(|n| n.to_str()), std::fs::read(wp))
            {
                zw.start_file(format!("{base}/{wp_name}"), opts)
                    .map_err(|e| e.to_string())?;
                zw.write_all(&wp_bytes).map_err(|e| e.to_string())?;
            }
        }
        report.frames += 1;
    }

    for (name, path) in wallpapers {
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("No se pudo leer {}: {e}", path.display()))?;
        zw.start_file(format!("fondos/{name}"), opts)
            .map_err(|e| e.to_string())?;
        zw.write_all(&bytes).map_err(|e| e.to_string())?;
        report.wallpapers += 1;
    }

    zw.finish().map_err(|e| e.to_string())?;
    Ok(report)
}

/// Empaqueta en un `.zip` todos los marcos y fondos en `app_dir` (`temas/` y `fondos/`).
pub fn export_pack_zip<W: Write + Seek>(app_dir: &Path, writer: W) -> Result<ExportReport, String> {
    export_pack_zip_with_fondos(app_dir, None, writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Mismo `theme.json` que trae el Mega Pack para god-of-war.
    const GOW: &str = r##"{
  "id": "god-of-war", "name": "God of War", "system": "ps5", "frame": "frame.png",
  "accent_color": "#DC3E2A", "accent_rgb": [220, 62, 42],
  "viewport_rect": { "x": 0.165, "y": 0.1471, "w": 0.6701, "h": 0.6979 },
  "viewport_px": { "x": 227, "y": 113, "w": 922, "h": 536 },
  "resolution": [1376, 768]
}"##;

    fn frame_json(id: &str, name: &str, system: &str, accent: &str) -> String {
        format!(
            r##"{{"id":"{id}","name":"{name}","system":"{system}","frame":"frame.png","accent_color":"{accent}","viewport_rect":{{"x":0.165,"y":0.1471,"w":0.6701,"h":0.6979}}}}"##
        )
    }

    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            w.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("np-pack-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn theme_del_megapack_es_valido() {
        let t: ThemeJson = serde_json::from_str(GOW).unwrap();
        let m = validate_theme(&t).unwrap();
        assert_eq!(m.name, "God of War");
        assert_eq!(m.accent_rgb, Some([220, 62, 42]));
        let v = m.viewport.unwrap();
        assert!((v.x - 0.165).abs() < 1e-6 && (v.w - 0.6701).abs() < 1e-6);
    }

    #[test]
    fn catalogo_del_megapack() {
        let c = parse_catalog(r##"{"pack":"NitroPlay Mega Pack 24 Temas","version":"1.0","count":1,"themes":[{"id":"god-of-war","name":"God of War","system":"ps5","accent_color":"#DC3E2A","path":"temas/god-of-war"}]}"##).unwrap();
        assert_eq!(c.count, 1);
        assert_eq!(c.themes[0].path, "temas/god-of-war");
        assert!(parse_catalog("{no es json").is_err());
    }

    #[test]
    fn rechaza_viewport_y_color_incoherentes() {
        let fuera = GOW.replace("\"w\": 0.6701", "\"w\": 0.9");
        let t: ThemeJson = serde_json::from_str(&fuera).unwrap();
        assert!(validate_theme(&t).is_err());
        let color = GOW.replace("\"accent_rgb\": [220, 62, 42]", "\"accent_rgb\": [1, 2, 3]");
        let t: ThemeJson = serde_json::from_str(&color).unwrap();
        assert!(validate_theme(&t).unwrap_err().contains("accent_rgb"));
        let px = GOW.replace("\"x\": 227", "\"x\": 400");
        let t: ThemeJson = serde_json::from_str(&px).unwrap();
        assert!(validate_theme(&t).unwrap_err().contains("viewport_px"));
    }

    #[test]
    fn importa_tema_y_descarta_originales_y_readme() {
        let zip = make_zip(&[
            ("catalog.json", b"{}"),
            ("README.txt", b"hola"),
            ("originales/god-of-war.png", b"pesado"),
            ("temas/god-of-war/theme.json", GOW.as_bytes()),
            ("temas/god-of-war/frame.png", b"marco"),
        ]);
        let dest = tmp("importa");
        let r = import_zip(Cursor::new(zip), &dest).unwrap();
        assert_eq!(r.imported, vec!["god-of-war".to_string()]);
        assert!(r.skipped.is_empty());
        assert!(dest.join("temas/god-of-war/frame.png").is_file());
        assert!(!dest.join("originales").exists());
        assert!(!dest.join("README.txt").exists());
    }

    #[test]
    fn fusiona_fondo_en_tema_existente() {
        let dest = tmp("fusiona");
        let primero = make_zip(&[("temas/god-of-war/theme.json", GOW.as_bytes()), ("temas/god-of-war/frame.png", b"marco")]);
        import_zip(Cursor::new(primero), &dest).unwrap();
        let fondo = make_zip(&[("temas/god-of-war/wallpaper.jpg", b"fondo")]);
        let r = import_zip(Cursor::new(fondo), &dest).unwrap();
        assert_eq!(r.merged_wallpaper, vec!["god-of-war".to_string()]);
        assert!(r.imported.is_empty());
        assert!(dest.join("temas/god-of-war/wallpaper.jpg").is_file());
        assert!(dest.join("temas/god-of-war/theme.json").is_file());
    }

    #[test]
    fn tema_invalido_no_deja_archivos_a_medias() {
        let malo = GOW.replace("\"w\": 0.6701", "\"w\": 0.9");
        let zip = make_zip(&[("temas/god-of-war/theme.json", malo.as_bytes()), ("temas/god-of-war/frame.png", b"marco")]);
        let dest = tmp("malo");
        let r = import_zip(Cursor::new(zip), &dest).unwrap();
        assert!(r.imported.is_empty());
        assert_eq!(r.skipped.len(), 1);
        assert!(!dest.join("temas/god-of-war").exists());
    }

    #[test]
    fn rutas_peligrosas_se_rechazan() {
        let zip = make_zip(&[("temas/../../evil.txt", b"x"), ("temas/god-of-war/theme.json", GOW.as_bytes()), ("temas/god-of-war/frame.png", b"m")]);
        let dest = tmp("slip");
        let r = import_zip(Cursor::new(zip), &dest).unwrap();
        assert!(r.skipped.iter().any(|(n, _)| n.contains("evil")));
        assert!(!dest.parent().unwrap().join("evil.txt").exists());
        assert_eq!(r.imported, vec!["god-of-war".to_string()]);
    }

    #[test]
    fn id_de_carpeta_y_json_deben_coincidir() {
        let otro = GOW.replace("\"id\": \"god-of-war\"", "\"id\": \"otro\"");
        let zip = make_zip(&[("temas/god-of-war/theme.json", otro.as_bytes()), ("temas/god-of-war/frame.png", b"m")]);
        let dest = tmp("id");
        let r = import_zip(Cursor::new(zip), &dest).unwrap();
        assert!(r.imported.is_empty());
        assert!(r.skipped[0].1.contains("theme.json dice id"));
    }

    #[test]
    fn zip_sin_temas_es_error() {
        let zip = make_zip(&[("catalog.json", b"{}")]);
        assert!(import_zip(Cursor::new(zip), &tmp("vacio")).is_err());
    }

    #[test]
    fn zip_vacio_opcional_no_falla() {
        let zip = make_zip(&[]);
        let r = import_zip_optional(Cursor::new(zip), &tmp("vacio-opt")).unwrap();
        assert!(r.imported.is_empty() && r.imported_wallpapers.is_empty());
    }

    #[test]
    fn importa_y_escanea_17_marcos_reales_e_ignora_originales() {
        let src = tmp("real-src");
        let dest = tmp("real-dest");
        let marcos = [
            ("astro-bot", "Astro Bot", "ps5", "#2979FF"),
            ("cyberpunk-2077", "Cyberpunk 2077", "ps5", "#FCEE09"),
            ("final-fantasy-vii", "Final Fantasy VII", "ps5", "#1DB954"),
            ("pokemon", "Pokémon", "switch", "#FFCB05"),
            ("red-dead-redemption-2", "Red Dead Redemption 2", "ps4", "#CC0000"),
            ("resident-evil", "Resident Evil", "ps5", "#B71C1C"),
        ];
        let png_hdr = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        for (id, name, sys, acc) in marcos {
            let d = src.join("marcos").join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("theme.json"), frame_json(id, name, sys, acc)).unwrap();
            std::fs::write(d.join("frame.png"), &png_hdr).unwrap();
        }
        // 11 marcos en la raiz con centro negro
        let jpg_hdr = [0xFFu8, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F'];
        let root_frames = [
            "God of War.jpg",
            "Spider-Man.jpg",
            "Ghost of Tsushima.png",
            "Horizon.jpg",
            "Crash.png",
            "The Last of Us.jpg",
            "Elden Ring.jpg",
            "Tears of the Kingdom.png",
            "PS1 Clásico.png",
            "Bloodborne.jpg",
            "Super Mario.png",
        ];
        for w in root_frames {
            let bytes: &[u8] = if w.ends_with(".png") { &png_hdr } else { &jpg_hdr };
            std::fs::write(src.join(w), bytes).unwrap();
        }
        // Carpeta originales/ debe ignorarse por completo
        let orig_marco = src.join("originales").join("astro-bot");
        std::fs::create_dir_all(&orig_marco).unwrap();
        std::fs::write(orig_marco.join("theme.json"), frame_json("astro-bot-orig", "Orig", "ps5", "#000000")).unwrap();
        std::fs::write(orig_marco.join("frame.png"), &png_hdr).unwrap();
        std::fs::write(src.join("originales").join("backup-raw.png"), &png_hdr).unwrap();

        let direct = scan_themes_dir(&src);
        assert_eq!(direct.len(), 17);
        assert!(direct.iter().any(|t| t.meta.id == "ps1-clasico" && t.meta.system == "retro"));
        assert!(direct.iter().any(|t| t.meta.id == "tears-of-the-kingdom" && t.meta.system == "switch"));

        let report = import_folder(&src, &dest).unwrap();
        assert_eq!(report.imported.len(), 17);
        assert!(report.imported_wallpapers.is_empty());
        assert!(report.skipped.is_empty());
        assert!(!dest.join("temas").join("astro-bot-orig").exists());
        assert!(!dest.join("fondos").exists());
        assert!(dest.join("temas").join("god-of-war").join("frame.jpg").is_file());
        assert!(dest.join("temas").join("ps1-clasico").join("frame.png").is_file());

        let installed = scan_themes_dir(&dest.join("temas"));
        assert_eq!(installed.len(), 17);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn exporta_y_reimporta_pack_con_marcos_y_fondos() {
        let app = tmp("exp-app");
        let marco = app.join("temas").join("god-of-war");
        let fondos = app.join("fondos");
        std::fs::create_dir_all(&marco).unwrap();
        std::fs::create_dir_all(&fondos).unwrap();
        std::fs::write(marco.join("theme.json"), GOW).unwrap();
        std::fs::write(marco.join("frame.png"), b"\x89PNG\r\n\x1a\nmarco").unwrap();
        std::fs::write(fondos.join("elden-ring.jpg"), b"\xFF\xD8\xFF\xE0fondo").unwrap();

        let mut buf = Cursor::new(Vec::new());
        let exp = export_pack_zip(&app, &mut buf).unwrap();
        assert_eq!(exp, ExportReport { frames: 1, wallpapers: 1 });

        let restored = tmp("exp-restored");
        buf.set_position(0);
        let imp = import_zip(buf, &restored).unwrap();
        assert_eq!(imp.imported, vec!["god-of-war".to_string()]);
        assert_eq!(imp.imported_wallpapers, vec!["elden-ring.jpg".to_string()]);
        assert!(restored.join("temas").join("god-of-war").join("frame.png").is_file());
        assert!(restored.join("fondos").join("elden-ring.jpg").is_file());

        let _ = std::fs::remove_dir_all(&app);
        let _ = std::fs::remove_dir_all(&restored);
    }
}
