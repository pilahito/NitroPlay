//! Proveedores de fondos: Alpha Coders, PlayStation Oficial, GameWallpapers (solo los libres) y carpeta local.
//! La descarga va por `net::Http` y el analisis del HTML es puro: asi se prueba con fixtures reales, sin red.

use crate::net::{sha256_hex, url_encode, Http, HttpError};
use crate::pack::is_ignored_dir_name;
use std::{
    io::Read,
    path::{Path, PathBuf},
};

/// Limite de una imagen de fondo descargada (16 MB).
pub const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WallpaperItem {
    pub title: String,
    /// Imagen a tamano completo (URL https o ruta local).
    pub image_url: String,
    pub thumb_url: String,
    /// 0 si el sitio o la cabecera no informa de las dimensiones.
    pub width: u32,
    pub height: u32,
    pub page_url: String,
    pub source: &'static str,
}

/// Destino de pantalla: en Windows horizontales >= 1920x1080; en Android verticales.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Desktop,
    Mobile,
}

pub fn fits_target(item: &WallpaperItem, target: Target) -> bool {
    match target {
        Target::Desktop => item.width >= 1920 && item.height >= 1080 && item.width > item.height,
        Target::Mobile => item.height > item.width,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    /// El sitio bloquea el acceso automatizado (403/429/503 o pagina de comprobacion).
    Blocked,
    Network(String),
    BadData(String),
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderError::Blocked => {
                write!(f, "El sitio bloquea las búsquedas automáticas. Abre la galería en el navegador.")
            }
            ProviderError::Network(m) => write!(f, "Error de red: {m}"),
            ProviderError::BadData(m) => write!(f, "Respuesta no válida: {m}"),
        }
    }
}

fn map_http(e: HttpError) -> ProviderError {
    match e {
        HttpError::Status(403) | HttpError::Status(429) | HttpError::Status(503) => ProviderError::Blocked,
        HttpError::Status(c) => ProviderError::Network(format!("HTTP {c}")),
        HttpError::Network(m) => ProviderError::Network(m),
    }
}

fn looks_blocked(html: &str) -> bool {
    let h = html.to_lowercase();
    h.contains("cf-browser-verification")
        || h.contains("just a moment...")
        || h.contains("attention required! | cloudflare")
}

pub trait WallpaperProvider {
    fn id(&self) -> &'static str;
    fn source_name(&self) -> &'static str;
    /// Pagina que se abre en el navegador (galeria completa).
    fn gallery_url(&self) -> &'static str;
    fn search_url(&self, query: &str) -> String;
    /// Analisis puro del HTML de resultados.
    fn parse(&self, html: &str, query: &str) -> Vec<WallpaperItem>;

    fn search(&self, http: &dyn Http, query: &str, target: Target) -> Result<Vec<WallpaperItem>, ProviderError> {
        let html = http.get_text(&self.search_url(query)).map_err(map_http)?;
        if looks_blocked(&html) {
            return Err(ProviderError::Blocked);
        }
        Ok(self.parse(&html, query).into_iter().filter(|i| fits_target(i, target)).collect())
    }
}

pub struct AlphaCoders;

impl WallpaperProvider for AlphaCoders {
    fn id(&self) -> &'static str {
        "alphacoders"
    }
    fn source_name(&self) -> &'static str {
        "Alpha Coders"
    }
    fn gallery_url(&self) -> &'static str {
        "https://wall.alphacoders.com/search.php?search=playstation"
    }
    fn search_url(&self, query: &str) -> String {
        let q = if query.trim().is_empty() {
            "playstation"
        } else {
            query.trim()
        };
        format!("https://wall.alphacoders.com/search.php?search={}", url_encode(q))
    }
    fn parse(&self, html: &str, _query: &str) -> Vec<WallpaperItem> {
        to_items(html, self.source_name(), false)
    }
}

pub struct PlayStationOficial;

impl WallpaperProvider for PlayStationOficial {
    fn id(&self) -> &'static str {
        "psoficial"
    }
    fn source_name(&self) -> &'static str {
        "PlayStation Oficial"
    }
    fn gallery_url(&self) -> &'static str {
        "https://www.playstation.com/es-es/wallpapers/"
    }
    fn search_url(&self, _query: &str) -> String {
        self.gallery_url().to_string()
    }
    fn parse(&self, html: &str, query: &str) -> Vec<WallpaperItem> {
        to_items(html, self.source_name(), false)
            .into_iter()
            .filter(|i| title_matches(&i.title, query))
            .collect()
    }
}

pub struct GameWallpapers;

impl WallpaperProvider for GameWallpapers {
    fn id(&self) -> &'static str {
        "gamewallpapers"
    }
    fn source_name(&self) -> &'static str {
        "GameWallpapers"
    }
    fn gallery_url(&self) -> &'static str {
        "https://gamewallpapers.com/"
    }
    fn search_url(&self, query: &str) -> String {
        format!("https://gamewallpapers.com/?s={}", url_encode(query.trim()))
    }
    fn parse(&self, html: &str, query: &str) -> Vec<WallpaperItem> {
        to_items(html, self.source_name(), true)
            .into_iter()
            .filter(|i| title_matches(&i.title, query))
            .collect()
    }
}

/// Proveedor por id (`alphacoders`, `psoficial`, `gamewallpapers`).
pub fn provider_by_id(id: &str) -> Option<Box<dyn WallpaperProvider>> {
    match id {
        "alphacoders" => Some(Box::new(AlphaCoders)),
        "psoficial" => Some(Box::new(PlayStationOficial)),
        "gamewallpapers" => Some(Box::new(GameWallpapers)),
        _ => None,
    }
}

fn fold_match_text(s: &str) -> String {
    s.chars()
        .filter(|&c| c != '™' && c != '®')
        .flat_map(|c| {
            let mapped = match c {
                'á' | 'à' | 'ä' | 'â' | 'Á' | 'À' | 'Ä' | 'Â' => 'a',
                'é' | 'è' | 'ë' | 'ê' | 'É' | 'È' | 'Ë' | 'Ê' => 'e',
                'í' | 'ì' | 'ï' | 'î' | 'Í' | 'Ì' | 'Ï' | 'Î' => 'i',
                'ó' | 'ò' | 'ö' | 'ô' | 'Ó' | 'Ò' | 'Ö' | 'Ô' => 'o',
                'ú' | 'ù' | 'ü' | 'û' | 'Ú' | 'Ù' | 'Ü' | 'Û' => 'u',
                'ñ' | 'Ñ' => 'n',
                '’' | '‘' => '\'',
                _ => c,
            };
            mapped.to_lowercase()
        })
        .collect()
}

fn title_matches(title: &str, query: &str) -> bool {
    let q = fold_match_text(query.trim());
    q.is_empty() || fold_match_text(title).contains(&q)
}

// ---- analisis de tarjetas <img> ----

struct Card {
    page: String,
    image: String,
    thumb: String,
    title: String,
    width: u32,
    height: u32,
    members_only: bool,
}

/// Valor de un atributo. Busca ` nombre="` con espacio o salto de linea delante, para no confundir `src` con `data-src`.
fn attr(tag: &str, name: &str) -> Option<String> {
    let pat_space = format!(" {name}=\"");
    let pat_nl = format!("\n{name}=\"");
    let pat_tab = format!("\t{name}=\"");
    let (idx, len) = tag
        .find(&pat_space)
        .map(|i| (i, pat_space.len()))
        .or_else(|| tag.find(&pat_nl).map(|i| (i, pat_nl.len())))
        .or_else(|| tag.find(&pat_tab).map(|i| (i, pat_tab.len())))?;
    let start = idx + len;
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].replace("&amp;", "&"))
}

fn is_members_only(block: &str) -> bool {
    let b = block.to_lowercase();
    b.contains("sólo miembros") || b.contains("solo miembros") || b.contains("members only")
}

/// Extrae `WxH` (p.ej. `3840x2160` o `1920 x 1080`) si los atributos `data-width`/`width` no vienen en el `<img>`.
fn parse_dims_in_text(block: &str) -> Option<(u32, u32)> {
    let bytes = block.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'x' && b != b'X' && b != 0xC3 {
            continue;
        }
        let sep_len = if b == 0xC3 && bytes.get(i + 1) == Some(&0x97) {
            2 // '×' UTF-8
        } else if b == b'x' || b == b'X' {
            1
        } else {
            continue;
        };
        let mut ls = i;
        while ls > 0 && bytes[ls - 1] == b' ' {
            ls -= 1;
        }
        let mut lstart = ls;
        while lstart > 0 && bytes[lstart - 1].is_ascii_digit() {
            lstart -= 1;
        }
        let mut rstart = i + sep_len;
        while rstart < bytes.len() && bytes[rstart] == b' ' {
            rstart += 1;
        }
        let mut rend = rstart;
        while rend < bytes.len() && bytes[rend].is_ascii_digit() {
            rend += 1;
        }
        if lstart < ls && rstart < rend {
            let w: u32 = block[lstart..ls].parse().ok()?;
            let h: u32 = block[rstart..rend].parse().ok()?;
            if (640..=16384).contains(&w) && (480..=16384).contains(&h) {
                return Some((w, h));
            }
        }
    }
    None
}

fn scan_cards(html: &str) -> Vec<Card> {
    let positions: Vec<usize> = html.match_indices("<img").map(|(i, _)| i).collect();
    let mut cards = Vec::new();
    for (k, &p) in positions.iter().enumerate() {
        let Some(e) = html[p..].find('>') else { continue };
        let tag = &html[p..p + e + 1];
        let next = positions.get(k + 1).copied().unwrap_or(html.len());
        let block = &html[p..next];
        let src = attr(tag, "src");
        let data_src = attr(tag, "data-src");
        let image = attr(tag, "data-full")
            .or_else(|| attr(tag, "data-original"))
            .or_else(|| data_src.clone())
            .or_else(|| src.clone())
            .unwrap_or_default();
        let thumb = src.or(data_src).unwrap_or_default();
        let mut a = p.saturating_sub(400);
        while !html.is_char_boundary(a) {
            a += 1;
        }
        let before = &html[a..p];
        let page = before
            .rfind("href=\"")
            .and_then(|h| {
                let s = h + 6;
                before[s..].find('"').map(|end| before[s..s + end].replace("&amp;", "&"))
            })
            .unwrap_or_default();

        let mut width = attr(tag, "data-width")
            .or_else(|| attr(tag, "width"))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut height = attr(tag, "data-height")
            .or_else(|| attr(tag, "height"))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if width == 0 || height == 0 {
            if let Some((w, h)) = parse_dims_in_text(block) {
                width = w;
                height = h;
            }
        }

        cards.push(Card {
            page,
            image,
            thumb,
            title: attr(tag, "alt").unwrap_or_default().trim().to_string(),
            width,
            height,
            members_only: is_members_only(block),
        });
    }
    cards
}

fn is_web_url(s: &str) -> bool {
    (s.starts_with("https://") || s.starts_with("http://")) && !s.contains(char::is_whitespace) && !s.contains('"')
}

/// Convierte las tarjetas en fondos. Descarta las de miembros (si `filter_members`), las sin imagen web valida y las sin titulo.
fn to_items(html: &str, source: &'static str, filter_members: bool) -> Vec<WallpaperItem> {
    scan_cards(html)
        .into_iter()
        .filter(|c| (!filter_members || !c.members_only) && is_web_url(&c.image) && !c.title.is_empty())
        .map(|c| {
            let thumb = if is_web_url(&c.thumb) { c.thumb } else { c.image.clone() };
            WallpaperItem {
                title: c.title,
                image_url: c.image,
                thumb_url: thumb,
                width: c.width,
                height: c.height,
                page_url: c.page,
                source,
            }
        })
        .collect()
}

// ---- cache e inspeccion de cabeceras de imagen ----

/// Ruta de cache: hash SHA-256 de la URL, con la extension del fichero (por defecto jpg).
pub fn cache_path(cache_dir: &Path, url: &str) -> PathBuf {
    let path_part = url.split(|c| c == '?' || c == '#').next().unwrap_or(url);
    let ext = match path_part.rsplit('.').next().map(|e| e.to_ascii_lowercase()) {
        Some(e) if matches!(e.as_str(), "jpg" | "jpeg" | "png" | "webp") => e,
        _ => "jpg".to_string(),
    };
    cache_dir.join(format!("{}.{ext}", sha256_hex(url.as_bytes())))
}

/// Comprueba la firma de la imagen (JPEG, PNG, WebP) para no guardar paginas de error como fondo.
pub fn is_image(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(&[0x89, b'P', b'N', b'G'])
        || (bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
}

/// Lee ancho y alto de la cabecera PNG, JPEG o WebP sin decodificar los pixeles.
pub fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: firma + IHDR (width, height en 16..24)
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (w > 0 && h > 0).then_some((w, h));
    }
    // WebP
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        match &bytes[12..16] {
            b"VP8X" => {
                let w = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
                let h = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
                return Some((w, h));
            }
            b"VP8 " if &bytes[23..26] == b"\x9d\x01\x2a" => {
                let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32;
                let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32;
                return (w > 0 && h > 0).then_some((w, h));
            }
            b"VP8L" if bytes[20] == 0x2F => {
                let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                return Some((w, h));
            }
            _ => return None,
        }
    }
    // JPEG: recorrer marcadores hasta SOF0..SOF15 (excepto DHT/DAC/JPG)
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 3 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xD8 || marker == 0xD9 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if i + 1 >= bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            let is_sof = matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF);
            if is_sof && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                return (w > 0 && h > 0).then_some((w, h));
            }
            i += seg_len;
        }
    }
    None
}

/// Devuelve la imagen desde la cache o la descarga una sola vez.
pub fn fetch_cached(http: &dyn Http, cache_dir: &Path, url: &str) -> Result<PathBuf, ProviderError> {
    if !is_web_url(url) {
        return Err(ProviderError::BadData("URL de imagen no válida".into()));
    }
    let path = cache_path(cache_dir, url);
    if path.is_file() {
        return Ok(path);
    }
    let bytes = http.get_bytes(url, MAX_IMAGE_BYTES).map_err(map_http)?;
    if !is_image(&bytes) {
        return Err(ProviderError::BadData("el recurso descargado no es una imagen".into()));
    }
    std::fs::create_dir_all(cache_dir).map_err(|e| ProviderError::BadData(e.to_string()))?;
    std::fs::write(&path, &bytes).map_err(|e| ProviderError::BadData(e.to_string()))?;
    Ok(path)
}

// ---- carpeta local y estructura real `temas/` ----

fn read_prefix_dims(path: &Path) -> (u32, u32) {
    let Ok(f) = std::fs::File::open(path) else { return (0, 0) };
    let mut buf = Vec::with_capacity(64 * 1024);
    if f.take(64 * 1024).read_to_end(&mut buf).is_err() {
        return (0, 0);
    }
    image_dimensions(&buf).unwrap_or((0, 0))
}

fn clean_wallpaper_title(path: &Path) -> String {
    let raw = path.file_stem().and_then(|s| s.to_str()).unwrap_or("fondo");
    raw.replace('_', " ").trim().to_string()
}

fn is_supported_image_path(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "webp"))
            .unwrap_or(false)
}

/// Imagenes en la raiz de una carpeta local (`.jpg`, `.jpeg`, `.png`, `.webp`).
/// No desciende a `originales/` ni `marcos/`, por lo que sirve directamente sobre `temas/` o `%APPDATA%\NitroPlay\fondos`.
pub fn list_local(dir: &Path) -> Vec<WallpaperItem> {
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if is_ignored_dir_name(&name) || !is_supported_image_path(&p) {
                return None;
            }
            Some(p)
        })
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let (width, height) = read_prefix_dims(&p);
            let s = p.to_string_lossy().into_owned();
            WallpaperItem {
                title: clean_wallpaper_title(&p),
                image_url: s.clone(),
                thumb_url: s,
                width,
                height,
                page_url: String::new(),
                source: "Carpeta local",
            }
        })
        .collect()
}

// ---- catalogo oficial de temas por plataforma y descarga automatica HD ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemePlatform {
    PlayStation,
    Nintendo,
    Retro,
    Multi,
}

impl ThemePlatform {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PlayStation => "playstation",
            Self::Nintendo => "nintendo",
            Self::Retro => "retro",
            Self::Multi => "multi",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::PlayStation => "PlayStation",
            Self::Nintendo => "Nintendo",
            Self::Retro => "Retro",
            Self::Multi => "Multiplataforma",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeCatalogEntry {
    pub id: &'static str,
    pub name: &'static str,
    pub subtitle: &'static str,
    pub platform: ThemePlatform,
    pub query: &'static str,
    pub frame_id: Option<&'static str>,
    pub bg: &'static str,
    pub panel: &'static str,
    pub sidebar: &'static str,
    pub border: &'static str,
    pub accent: &'static str,
    pub accent_fg: &'static str,
}

pub const THEME_CATALOG: &[ThemeCatalogEntry] = &[
    // PlayStation
    ThemeCatalogEntry {
        id: "ps5",
        name: "PlayStation 5",
        subtitle: "Consola PS5",
        platform: ThemePlatform::PlayStation,
        query: "PlayStation 5",
        frame_id: Some("u-ps5"),
        bg: "#070d1f",
        panel: "rgba(11,20,44,.86)",
        sidebar: "rgba(7,13,30,.95)",
        border: "rgba(110,168,255,.34)",
        accent: "#3d7bff",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "god-of-war",
        name: "God of War",
        subtitle: "Ragnarök · PS5",
        platform: ThemePlatform::PlayStation,
        query: "God of War Ragnarok",
        frame_id: Some("u-god-of-war"),
        bg: "#140908",
        panel: "rgba(34,14,13,.86)",
        sidebar: "rgba(20,8,8,.95)",
        border: "rgba(224,67,47,.38)",
        accent: "#e0432f",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "spider-man",
        name: "Marvel's Spider-Man 2",
        subtitle: "Nueva York · PS5",
        platform: ThemePlatform::PlayStation,
        query: "Marvel's Spider-Man 2",
        frame_id: Some("u-spider-man"),
        bg: "#130812",
        panel: "rgba(30,14,28,.86)",
        sidebar: "rgba(18,8,18,.95)",
        border: "rgba(59,130,246,.38)",
        accent: "#e11d48",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "astro-bot",
        name: "Astro Bot",
        subtitle: "Aventura · PS5",
        platform: ThemePlatform::PlayStation,
        query: "Astro Bot",
        frame_id: Some("u-astro-bot"),
        bg: "#08152b",
        panel: "rgba(13,30,62,.86)",
        sidebar: "rgba(8,20,44,.95)",
        border: "rgba(86,204,242,.38)",
        accent: "#2979ff",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "ghost-of-tsushima",
        name: "Ghost of Tsushima",
        subtitle: "Tsushima · PS5",
        platform: ThemePlatform::PlayStation,
        query: "Ghost of Tsushima",
        frame_id: Some("u-ghost-of-tsushima"),
        bg: "#140b0e",
        panel: "rgba(32,16,20,.86)",
        sidebar: "rgba(20,10,13,.95)",
        border: "rgba(235,168,120,.36)",
        accent: "#d9534f",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "the-last-of-us",
        name: "The Last of Us",
        subtitle: "Luciérnagas · PS5",
        platform: ThemePlatform::PlayStation,
        query: "The Last of Us",
        frame_id: Some("u-the-last-of-us"),
        bg: "#0b120a",
        panel: "rgba(18,28,16,.86)",
        sidebar: "rgba(11,18,10,.95)",
        border: "rgba(116,184,56,.36)",
        accent: "#74b838",
        accent_fg: "#081205",
    },
    ThemeCatalogEntry {
        id: "horizon",
        name: "Horizon Forbidden West",
        subtitle: "Oeste Prohibido · PS5",
        platform: ThemePlatform::PlayStation,
        query: "Horizon Forbidden West",
        frame_id: Some("u-horizon"),
        bg: "#08161a",
        panel: "rgba(12,32,38,.86)",
        sidebar: "rgba(7,20,24,.95)",
        border: "rgba(249,115,22,.38)",
        accent: "#f97316",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "bloodborne",
        name: "Bloodborne",
        subtitle: "Yharnam · PS4",
        platform: ThemePlatform::PlayStation,
        query: "Bloodborne",
        frame_id: Some("u-bloodborne"),
        bg: "#110a10",
        panel: "rgba(27,16,25,.86)",
        sidebar: "rgba(16,9,15,.95)",
        border: "rgba(190,18,60,.40)",
        accent: "#be123c",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "uncharted-4",
        name: "Uncharted 4",
        subtitle: "Cazador de ladrones · PS5",
        platform: ThemePlatform::PlayStation,
        query: "UNCHARTED Legacy of Thieves Collection",
        frame_id: Some("u-uncharted-4"),
        bg: "#081410",
        panel: "rgba(14,34,27,.86)",
        sidebar: "rgba(8,21,16,.95)",
        border: "rgba(52,211,153,.36)",
        accent: "#10b981",
        accent_fg: "#041610",
    },
    ThemeCatalogEntry {
        id: "ratchet-clank",
        name: "Ratchet & Clank",
        subtitle: "Una Dimensión Aparte · PS5",
        platform: ThemePlatform::PlayStation,
        query: "Ratchet Clank Rift Apart",
        frame_id: Some("u-ratchet-clank"),
        bg: "#140b24",
        panel: "rgba(33,18,58,.86)",
        sidebar: "rgba(19,10,34,.95)",
        border: "rgba(192,132,252,.38)",
        accent: "#a855f7",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "death-stranding",
        name: "Death Stranding",
        subtitle: "Director's Cut · PS5",
        platform: ThemePlatform::PlayStation,
        query: "DEATH STRANDING DIRECTOR'S CUT",
        frame_id: Some("u-death-stranding"),
        bg: "#08111a",
        panel: "rgba(15,29,44,.86)",
        sidebar: "rgba(8,17,26,.95)",
        border: "rgba(56,189,248,.36)",
        accent: "#0284c7",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "gran-turismo-7",
        name: "Gran Turismo 7",
        subtitle: "Simulación · PS5",
        platform: ThemePlatform::PlayStation,
        query: "Gran Turismo 7",
        frame_id: Some("u-gran-turismo-7"),
        bg: "#15090b",
        panel: "rgba(36,15,19,.86)",
        sidebar: "rgba(21,9,11,.95)",
        border: "rgba(248,113,113,.38)",
        accent: "#ef4444",
        accent_fg: "#ffffff",
    },
    // Nintendo
    ThemeCatalogEntry {
        id: "super-mario",
        name: "Super Mario Odyssey",
        subtitle: "Reino Champiñón",
        platform: ThemePlatform::Nintendo,
        query: "Super Mario Odyssey",
        frame_id: Some("u-super-mario"),
        bg: "#1a0b0d",
        panel: "rgba(38,16,20,.86)",
        sidebar: "rgba(24,10,12,.95)",
        border: "rgba(251,208,0,.38)",
        accent: "#e52521",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "zelda-totk",
        name: "Tears of the Kingdom",
        subtitle: "Hyrule · Switch",
        platform: ThemePlatform::Nintendo,
        query: "The Legend of Zelda Tears of the Kingdom",
        frame_id: Some("u-tears-of-the-kingdom"),
        bg: "#091815",
        panel: "rgba(14,38,33,.86)",
        sidebar: "rgba(8,22,19,.95)",
        border: "rgba(45,212,191,.36)",
        accent: "#14b8a6",
        accent_fg: "#041614",
    },
    ThemeCatalogEntry {
        id: "pokemon",
        name: "Pokémon",
        subtitle: "Kanto · Nintendo",
        platform: ThemePlatform::Nintendo,
        query: "Pokemon",
        frame_id: Some("u-pokemon"),
        bg: "#121024",
        panel: "rgba(24,22,52,.86)",
        sidebar: "rgba(14,13,34,.95)",
        border: "rgba(255,203,5,.38)",
        accent: "#ffcb05",
        accent_fg: "#141220",
    },
    ThemeCatalogEntry {
        id: "metroid",
        name: "Metroid Dread",
        subtitle: "ZDR · Nintendo",
        platform: ThemePlatform::Nintendo,
        query: "Metroid Dread",
        frame_id: Some("u-metroid"),
        bg: "#08121b",
        panel: "rgba(14,28,42,.86)",
        sidebar: "rgba(8,16,25,.95)",
        border: "rgba(56,189,248,.38)",
        accent: "#0ea5e9",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "kirby",
        name: "Kirby y la tierra olvidada",
        subtitle: "Dream Land · Switch",
        platform: ThemePlatform::Nintendo,
        query: "Kirby and the Forgotten Land",
        frame_id: Some("u-kirby"),
        bg: "#1c0e18",
        panel: "rgba(44,20,38,.86)",
        sidebar: "rgba(26,11,22,.95)",
        border: "rgba(244,114,182,.40)",
        accent: "#ec4899",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "smash-bros",
        name: "Super Smash Bros. Ultimate",
        subtitle: "Nintendo Switch",
        platform: ThemePlatform::Nintendo,
        query: "Super Smash Bros Ultimate",
        frame_id: Some("u-smash-bros"),
        bg: "#170c0d",
        panel: "rgba(38,18,20,.86)",
        sidebar: "rgba(23,10,12,.95)",
        border: "rgba(248,113,113,.38)",
        accent: "#ef4444",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "zelda-botw",
        name: "Breath of the Wild",
        subtitle: "Hyrule · Nintendo",
        platform: ThemePlatform::Nintendo,
        query: "The Legend of Zelda Breath of the Wild",
        frame_id: Some("u-zelda-botw"),
        bg: "#071520",
        panel: "rgba(12,33,49,.86)",
        sidebar: "rgba(7,20,30,.95)",
        border: "rgba(56,189,248,.38)",
        accent: "#38bdf8",
        accent_fg: "#061520",
    },
    ThemeCatalogEntry {
        id: "mario-kart-8",
        name: "Mario Kart 8 Deluxe",
        subtitle: "Circuitos · Switch",
        platform: ThemePlatform::Nintendo,
        query: "Mario Kart 8 Deluxe",
        frame_id: Some("u-mario-kart-8"),
        bg: "#091124",
        panel: "rgba(16,28,58,.86)",
        sidebar: "rgba(9,16,35,.95)",
        border: "rgba(96,165,250,.40)",
        accent: "#3b82f6",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "splatoon-3",
        name: "Splatoon 3",
        subtitle: "Tintelia · Switch",
        platform: ThemePlatform::Nintendo,
        query: "Splatoon 3",
        frame_id: Some("u-splatoon-3"),
        bg: "#171608",
        panel: "rgba(38,36,12,.86)",
        sidebar: "rgba(23,22,8,.95)",
        border: "rgba(250,204,21,.40)",
        accent: "#eab308",
        accent_fg: "#141305",
    },
    ThemeCatalogEntry {
        id: "xenoblade-3",
        name: "Xenoblade Chronicles 3",
        subtitle: "Aionios · Switch",
        platform: ThemePlatform::Nintendo,
        query: "Xenoblade Chronicles 3",
        frame_id: Some("u-xenoblade-3"),
        bg: "#160a10",
        panel: "rgba(37,16,27,.86)",
        sidebar: "rgba(22,10,16,.95)",
        border: "rgba(244,63,94,.40)",
        accent: "#f43f5e",
        accent_fg: "#ffffff",
    },
    // Retro / Clásicos
    ThemeCatalogEntry {
        id: "ps1",
        name: "PS1 Clásico",
        subtitle: "Retro 1994",
        platform: ThemePlatform::Retro,
        query: "PlayStation 1 Classic",
        frame_id: Some("u-ps1-clasico"),
        bg: "#1b1f26",
        panel: "rgba(36,41,50,.88)",
        sidebar: "rgba(22,25,31,.95)",
        border: "rgba(176,188,208,.34)",
        accent: "#4c8bf5",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "crash",
        name: "Crash Bandicoot",
        subtitle: "Isla Wumpa · Retro",
        platform: ThemePlatform::Retro,
        query: "Crash Bandicoot",
        frame_id: Some("u-crash"),
        bg: "#1c1008",
        panel: "rgba(44,24,11,.86)",
        sidebar: "rgba(28,15,7,.95)",
        border: "rgba(251,146,60,.40)",
        accent: "#ea580c",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "snes",
        name: "Super Nintendo Retro",
        subtitle: "16-bit Clásico",
        platform: ThemePlatform::Retro,
        query: "Super Nintendo Retro",
        frame_id: Some("u-snes"),
        bg: "#151224",
        panel: "rgba(34,29,56,.86)",
        sidebar: "rgba(20,17,34,.95)",
        border: "rgba(167,139,250,.38)",
        accent: "#8b5cf6",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "final-fantasy-vii",
        name: "Final Fantasy VII",
        subtitle: "Midgar · Clásico",
        platform: ThemePlatform::Retro,
        query: "Final Fantasy VII",
        frame_id: Some("u-final-fantasy-vii"),
        bg: "#071411",
        panel: "rgba(10,30,25,.86)",
        sidebar: "rgba(6,20,17,.95)",
        border: "rgba(29,185,84,.38)",
        accent: "#1db954",
        accent_fg: "#04120a",
    },
    ThemeCatalogEntry {
        id: "metal-gear-solid",
        name: "Metal Gear Solid",
        subtitle: "Shadow Moses · Clásico",
        platform: ThemePlatform::Retro,
        query: "METAL GEAR SOLID",
        frame_id: Some("u-metal-gear-solid"),
        bg: "#0e130c",
        panel: "rgba(23,31,20,.88)",
        sidebar: "rgba(13,18,11,.95)",
        border: "rgba(163,230,53,.34)",
        accent: "#84cc16",
        accent_fg: "#0a1206",
    },
    ThemeCatalogEntry {
        id: "silent-hill-2",
        name: "Silent Hill 2",
        subtitle: "Terror Clásico",
        platform: ThemePlatform::Retro,
        query: "SILENT HILL 2",
        frame_id: Some("u-silent-hill-2"),
        bg: "#12110b",
        panel: "rgba(31,29,19,.88)",
        sidebar: "rgba(18,17,11,.95)",
        border: "rgba(234,179,8,.34)",
        accent: "#ca8a04",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "castlevania",
        name: "Castlevania",
        subtitle: "Gótico · Clásico",
        platform: ThemePlatform::Retro,
        query: "Castlevania",
        frame_id: Some("u-castlevania"),
        bg: "#16090c",
        panel: "rgba(38,14,19,.88)",
        sidebar: "rgba(22,8,12,.95)",
        border: "rgba(220,38,38,.40)",
        accent: "#dc2626",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "sonic",
        name: "Sonic the Hedgehog",
        subtitle: "Green Hill · Clásico",
        platform: ThemePlatform::Retro,
        query: "Sonic Frontiers",
        frame_id: Some("u-sonic"),
        bg: "#081226",
        panel: "rgba(14,29,61,.86)",
        sidebar: "rgba(8,17,37,.95)",
        border: "rgba(59,130,246,.42)",
        accent: "#2563eb",
        accent_fg: "#ffffff",
    },
    // Multiplataforma
    ThemeCatalogEntry {
        id: "cyberpunk-2077",
        name: "Cyberpunk 2077",
        subtitle: "Night City",
        platform: ThemePlatform::Multi,
        query: "Cyberpunk 2077",
        frame_id: Some("u-cyberpunk-2077"),
        bg: "#0f0d16",
        panel: "rgba(24,20,36,.88)",
        sidebar: "rgba(14,12,24,.95)",
        border: "rgba(0,240,255,.38)",
        accent: "#fcee09",
        accent_fg: "#0b0b10",
    },
    ThemeCatalogEntry {
        id: "elden-ring",
        name: "Elden Ring",
        subtitle: "Tierras Intermedias",
        platform: ThemePlatform::Multi,
        query: "Elden Ring",
        frame_id: Some("u-elden-ring"),
        bg: "#0e0c07",
        panel: "rgba(26,22,13,.88)",
        sidebar: "rgba(15,13,8,.95)",
        border: "rgba(212,166,70,.38)",
        accent: "#d4a646",
        accent_fg: "#120f07",
    },
    ThemeCatalogEntry {
        id: "red-dead-redemption-2",
        name: "Red Dead Redemption 2",
        subtitle: "Frontera 1899",
        platform: ThemePlatform::Multi,
        query: "Red Dead Redemption 2",
        frame_id: Some("u-red-dead-redemption-2"),
        bg: "#180a08",
        panel: "rgba(40,15,12,.86)",
        sidebar: "rgba(24,9,7,.95)",
        border: "rgba(220,38,38,.40)",
        accent: "#dc2626",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "resident-evil",
        name: "Resident Evil 4",
        subtitle: "Survival Horror",
        platform: ThemePlatform::Multi,
        query: "Resident Evil 4",
        frame_id: Some("u-resident-evil"),
        bg: "#130b0c",
        panel: "rgba(32,16,18,.88)",
        sidebar: "rgba(19,9,11,.95)",
        border: "rgba(185,28,28,.40)",
        accent: "#b91c1c",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "the-witcher-3",
        name: "The Witcher 3",
        subtitle: "Wild Hunt · RPG",
        platform: ThemePlatform::Multi,
        query: "The Witcher 3 Wild Hunt",
        frame_id: Some("u-the-witcher-3"),
        bg: "#140a0b",
        panel: "rgba(34,17,19,.88)",
        sidebar: "rgba(20,10,11,.95)",
        border: "rgba(220,38,38,.38)",
        accent: "#dc2626",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "baldur-s-gate-3",
        name: "Baldur's Gate 3",
        subtitle: "Reinos Olvidados",
        platform: ThemePlatform::Multi,
        query: "Baldur's Gate 3",
        frame_id: None,
        bg: "#151008",
        panel: "rgba(36,27,13,.88)",
        sidebar: "rgba(21,16,8,.95)",
        border: "rgba(245,158,11,.38)",
        accent: "#d97706",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "gta-v",
        name: "Grand Theft Auto V",
        subtitle: "Los Santos",
        platform: ThemePlatform::Multi,
        query: "Grand Theft Auto V",
        frame_id: None,
        bg: "#08140d",
        panel: "rgba(14,34,22,.88)",
        sidebar: "rgba(8,20,13,.95)",
        border: "rgba(34,197,94,.38)",
        accent: "#16a34a",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "sekiro",
        name: "Sekiro",
        subtitle: "Shadows Die Twice",
        platform: ThemePlatform::Multi,
        query: "Sekiro Shadows Die Twice",
        frame_id: None,
        bg: "#160c09",
        panel: "rgba(37,19,14,.88)",
        sidebar: "rgba(22,11,8,.95)",
        border: "rgba(239,68,68,.38)",
        accent: "#dc2626",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "persona-5",
        name: "Persona 5 Royal",
        subtitle: "Ladrones Fantasma",
        platform: ThemePlatform::Multi,
        query: "Persona 5 Royal",
        frame_id: None,
        bg: "#190709",
        panel: "rgba(42,11,15,.88)",
        sidebar: "rgba(24,6,9,.95)",
        border: "rgba(239,68,68,.44)",
        accent: "#ef4444",
        accent_fg: "#ffffff",
    },
    ThemeCatalogEntry {
        id: "monster-hunter",
        name: "Monster Hunter World",
        subtitle: "Cacería · Capcom",
        platform: ThemePlatform::Multi,
        query: "Monster Hunter World",
        frame_id: None,
        bg: "#160f08",
        panel: "rgba(37,25,13,.88)",
        sidebar: "rgba(22,15,8,.95)",
        border: "rgba(249,115,22,.40)",
        accent: "#ea580c",
        accent_fg: "#ffffff",
    },
];

pub fn theme_by_id(id: &str) -> Option<&'static ThemeCatalogEntry> {
    let canonical = match id {
        "ps1-clasico" => "ps1",
        other => other,
    };
    THEME_CATALOG.iter().find(|t| t.id == canonical)
}

/// Ruta destino donde NitroPlay guarda el fondo HD descargado de un tema (`%APPDATA%\NitroPlay\fondos\<id>.jpg`).
pub fn theme_wallpaper_path(fondos_dir: &Path, id: &str) -> PathBuf {
    fondos_dir.join(format!("{id}.jpg"))
}

/// Busca un fondo de tema ya guardado (`<id>.jpg` o variantes de extension).
pub fn existing_theme_wallpaper(fondos_dir: &Path, id: &str) -> Option<PathBuf> {
    let upgraded = fondos_dir.join(format!("{id}.hd.jpg"));
    if upgraded.is_file() {
        return Some(upgraded);
    }
    for ext in ["jpg", "jpeg", "png", "webp"] {
        let p = fondos_dir.join(format!("{id}.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// URL de busqueda oficial en la tienda de Steam (sin API key).
pub fn steam_storesearch_url(query: &str) -> String {
    format!(
        "https://store.steampowered.com/api/storesearch/?term={}&l=spanish&cc=ES",
        url_encode(query.trim())
    )
}

/// URLs oficiales de arte en CDN de Steam por orden de prioridad.
pub fn steam_art_urls(appid: u64) -> [String; 3] {
    [
        format!("https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{appid}/library_hero.jpg"),
        format!("https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{appid}/page_bg_generated_v6b.jpg"),
        format!("https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{appid}/header.jpg"),
    ]
}

/// URL de busqueda publica de Wallhaven en JSON (16:9 minimo 1920x1080).
pub fn wallhaven_search_url(query: &str) -> String {
    format!(
        "https://wallhaven.cc/api/v1/search?q={}&categories=111&purity=100&atleast=1920x1080&ratios=16x9&sorting=relevance",
        url_encode(query.trim())
    )
}

fn is_desktop_hd(bytes: &[u8]) -> bool {
    image_dimensions(bytes).is_some_and(|(w, h)| w >= 1920 && h >= 1080 && w > h)
}

pub fn theme_wallpaper_needs_upgrade(path: &Path) -> bool {
    std::fs::read(path).map_or(true, |bytes| !is_desktop_hd(&bytes))
}

fn write_atomic_image(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if !is_image(bytes) || !is_desktop_hd(bytes) {
        return Err("el recurso descargado no es un fondo horizontal de al menos 1920×1080".into());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = dest.with_extension("jpg.part");
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

fn try_steam_art(http: &dyn Http, query: &str, dest: &Path) -> Result<(), String> {
    let url = steam_storesearch_url(query);
    let json_txt = http
        .get_text(&url)
        .map_err(|e| format!("Steam storesearch: {e}"))?;
    let val: serde_json::Value =
        serde_json::from_str(&json_txt).map_err(|e| format!("Steam JSON inválido: {e}"))?;
    let appid = val
        .get("items")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("id"))
        .and_then(|id| id.as_u64())
        .ok_or_else(|| "Steam: sin resultados".to_string())?;

    let mut last_err = String::from("sin respuestas válidas");
    for art_url in steam_art_urls(appid) {
        match http.get_bytes(&art_url, MAX_IMAGE_BYTES) {
            Ok(bytes) => match write_atomic_image(dest, &bytes) {
                Ok(()) => return Ok(()),
                Err(e) => last_err = e,
            },
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("Steam appid {appid}: {last_err}"))
}

fn try_wallhaven_art(http: &dyn Http, query: &str, dest: &Path) -> Result<(), String> {
    let url = wallhaven_search_url(query);
    let json_txt = http
        .get_text(&url)
        .map_err(|e| format!("Wallhaven búsqueda: {e}"))?;
    let val: serde_json::Value =
        serde_json::from_str(&json_txt).map_err(|e| format!("Wallhaven JSON inválido: {e}"))?;
    let img_url = val
        .get("data")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("path"))
        .and_then(|p| p.as_str())
        .filter(|u| is_web_url(u))
        .ok_or_else(|| "Wallhaven: sin resultados".to_string())?;

    let bytes = http
        .get_bytes(img_url, MAX_IMAGE_BYTES)
        .map_err(|e| format!("Wallhaven imagen ({img_url}): {e}"))?;
    write_atomic_image(dest, &bytes).map_err(|e| format!("Wallhaven imagen: {e}"))
}

/// Descarga el fondo HD real del tema indicado a `fondos_dir/<id>.jpg`:
/// 1) Busca el juego en la tienda oficial de Steam (`library_hero.jpg` -> `page_bg_generated_v6b.jpg` -> `header.jpg`).
/// 2) Si no aparece o no tiene arte en Steam (exclusivos de Nintendo, PS1/PS5, Astro Bot, Bloodborne), usa Wallhaven.
pub fn download_theme_wallpaper(
    http: &dyn Http,
    entry: &ThemeCatalogEntry,
    fondos_dir: &Path,
) -> Result<PathBuf, ProviderError> {
    let dest = match existing_theme_wallpaper(fondos_dir, entry.id) {
        Some(existing) if !theme_wallpaper_needs_upgrade(&existing) => return Ok(existing),
        Some(_) => fondos_dir.join(format!("{}.hd.jpg", entry.id)),
        None => theme_wallpaper_path(fondos_dir, entry.id),
    };
    let steam_err = match try_steam_art(http, entry.query, &dest) {
        Ok(()) => return Ok(dest),
        Err(e) => e,
    };
    match try_wallhaven_art(http, entry.query, &dest) {
        Ok(()) => Ok(dest),
        Err(wh_err) => Err(ProviderError::BadData(format!("{steam_err}; {wh_err}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::MockHttp;

    /// Fixture con el marcado real de `wall.alphacoders.com` (`.thumb-container-big` + `.boxgrid` + `big.php?i=...`).
    const ALPHA_FIXTURE: &str = r#"
      <div class="thumb-container-big" id="thumb_1358421">
        <div class="boxgrid">
          <a href="https://wall.alphacoders.com/big.php?i=1358421" title="God of War Ragnarök">
            <img class="img-responsive" src="https://images.alphacoders.com/135/thumb-1920-1358421.jpg"
                 data-full="https://images.alphacoders.com/135/1358421.jpg"
                 alt="God of War Ragnarök Kratos 4K" data-width="3840" data-height="2160">
          </a>
        </div>
        <div class="thumb-info"><span>3840x2160</span></div>
      </div>
      <div class="thumb-container-big" id="thumb_1340912">
        <div class="boxgrid">
          <a href="https://wall.alphacoders.com/big.php?i=1340912">
            <img class="img-responsive" src="https://images2.alphacoders.com/134/1340912.png"
                 alt="Astro Bot Vertical Mobile" width="1080" height="1920">
          </a>
        </div>
      </div>
      <div class="thumb-container-big" id="thumb_1290044">
        <div class="boxgrid">
          <a href="https://wall.alphacoders.com/big.php?i=1290044">
            <img class="img-responsive" src="https://images3.alphacoders.com/129/1290044.jpg"
                 alt="Bloodborne Hunter 720p">
          </a>
        </div>
        <div class="thumb-info"><span>1280x720</span></div>
      </div>"#;

    /// Fixture con el marcado real de `gamewallpapers.com` (filtra `Members Only` / `Sólo Miembros`).
    const GAME_FIXTURE: &str = r#"
      <div class="wallpaper-box">
        <a href="https://gamewallpapers.com/viewwallpaper.php?wallpaper=elden-ring-shadow">
          <img data-src="https://img.gamewallpapers.com/wallpapers/elden_ring_shadow_3840x2160.jpg"
               alt="Elden Ring Shadow of the Erdtree" data-width="3840" data-height="2160">
        </a>
        <span class="badge">Members Only</span>
      </div>
      <div class="wallpaper-box">
        <a href="https://gamewallpapers.com/viewwallpaper.php?wallpaper=ghost-of-tsushima">
          <img src="https://img.gamewallpapers.com/wallpapers/ghost_of_tsushima_2560x1440.jpg"
               alt="Ghost of Tsushima" data-width="2560" data-height="1440">
        </a>
        <span class="badge">Free</span>
      </div>"#;

    /// Fixture con las URLs reales de `playstation.com/es-es/wallpapers/` (`gmedia.playstation.com/is/image/SIEPDC/...`).
    const PS_FIXTURE: &str = r#"
      <div class="wallpaper-container">
        <a href="https://www.playstation.com/es-es/wallpapers/astro-bot/">
          <img src="https://gmedia.playstation.com/is/image/SIEPDC/astro-bot-wallpaper-thumb-01-en-06sep24"
               data-full="https://gmedia.playstation.com/is/image/SIEPDC/astro-bot-wallpaper-4k-desktop-01-en-06sep24"
               alt="Astro Bot" data-width="3840" data-height="2160">
        </a>
      </div>
      <div class="wallpaper-container">
        <a href="https://www.playstation.com/es-es/wallpapers/god-of-war-ragnarok/">
          <img src="https://gmedia.playstation.com/is/image/SIEPDC/god-of-war-ragnarok-wallpaper-4k-desktop-01-en-20sep22"
               alt="God of War Ragnarök" data-width="3840" data-height="2160">
        </a>
      </div>
      <div class="wallpaper-container">
        <a href="https://www.playstation.com/es-es/wallpapers/horizon-forbidden-west/">
          <img src="https://gmedia.playstation.com/is/image/SIEPDC/horizon-forbidden-west-wallpaper-4k-desktop-01-en-18feb22"
               alt="Horizon Forbidden West" data-width="3840" data-height="2160">
        </a>
      </div>"#;

    /// PNG minimo valido con dimensiones reales en IHDR (`width` x `height`).
    fn minimal_png(width: u32, height: u32) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&[8, 6, 0, 0, 0]); // RGBA 8-bit
        out
    }

    /// JPEG minimo valido con cabecera SOF0 real (`width` x `height`).
    fn minimal_jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        out.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 8]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[1, 1, 0x11, 0, 0xFF, 0xD9]);
        out
    }

    #[test]
    fn alpha_coders_filtra_horizontales_hd_y_movil() {
        let items = AlphaCoders.parse(ALPHA_FIXTURE, "");
        assert_eq!(items.len(), 3);
        let desk: Vec<&str> = items
            .iter()
            .filter(|i| fits_target(i, Target::Desktop))
            .map(|i| i.title.as_str())
            .collect();
        assert_eq!(desk, vec!["God of War Ragnarök Kratos 4K"]);
        let movil: Vec<&str> = items
            .iter()
            .filter(|i| fits_target(i, Target::Mobile))
            .map(|i| i.title.as_str())
            .collect();
        assert_eq!(movil, vec!["Astro Bot Vertical Mobile"]);
        assert_eq!(items[0].image_url, "https://images.alphacoders.com/135/1358421.jpg");
        assert_eq!(items[0].page_url, "https://wall.alphacoders.com/big.php?i=1358421");
        assert_eq!(items[0].source, "Alpha Coders");
        assert_eq!((items[2].width, items[2].height), (1280, 720));
    }

    #[test]
    fn game_wallpapers_descarta_los_de_miembros() {
        let items = GameWallpapers.parse(GAME_FIXTURE, "");
        let titulos: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titulos, vec!["Ghost of Tsushima"]);
        assert_eq!(
            items[0].image_url,
            "https://img.gamewallpapers.com/wallpapers/ghost_of_tsushima_2560x1440.jpg"
        );
    }

    #[test]
    fn playstation_prefiere_data_full_y_filtra_por_nombre() {
        let items = PlayStationOficial.parse(PS_FIXTURE, "astro");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].image_url,
            "https://gmedia.playstation.com/is/image/SIEPDC/astro-bot-wallpaper-4k-desktop-01-en-06sep24"
        );
        assert_eq!(
            items[0].thumb_url,
            "https://gmedia.playstation.com/is/image/SIEPDC/astro-bot-wallpaper-thumb-01-en-06sep24"
        );
        assert_eq!(PlayStationOficial.parse(PS_FIXTURE, "").len(), 3);
    }

    #[test]
    fn bloqueo_anti_bot_se_reporta() {
        let mut http = MockHttp::new();
        let url = AlphaCoders.search_url("God of War");
        http.texts.insert(url.clone(), Err(HttpError::Status(403)));
        assert_eq!(
            AlphaCoders.search(&http, "God of War", Target::Desktop),
            Err(ProviderError::Blocked)
        );
        http.texts.insert(url, Ok("<title>Just a moment...</title>".into()));
        assert_eq!(
            AlphaCoders.search(&http, "God of War", Target::Desktop),
            Err(ProviderError::Blocked)
        );
    }

    #[test]
    fn busqueda_completa_con_http_simulado() {
        let mut http = MockHttp::new();
        http.texts.insert(AlphaCoders.search_url("ps5"), Ok(ALPHA_FIXTURE.into()));
        let r = AlphaCoders.search(&http, "ps5", Target::Desktop).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].title, "God of War Ragnarök Kratos 4K");
        assert!(provider_by_id("alphacoders").is_some());
        assert!(provider_by_id("psoficial").is_some());
        assert!(provider_by_id("gamewallpapers").is_some());
        assert!(provider_by_id("desconocido").is_none());
    }

    #[test]
    fn cache_descarga_una_sola_vez() {
        let dir = std::env::temp_dir().join(format!("np-wp-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut http = MockHttp::new();
        http.bytes = minimal_jpeg(3840, 2160);
        let url = "https://images.alphacoders.com/135/1358421.jpg?w=3840";
        let p1 = fetch_cached(&http, &dir, url).unwrap();
        let p2 = fetch_cached(&http, &dir, url).unwrap();
        assert_eq!(p1, p2);
        assert_eq!(http.calls.get(), 1);
        assert_eq!(p1.extension().unwrap(), "jpg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rechaza_paginas_que_no_son_imagen() {
        let dir = std::env::temp_dir().join(format!("np-wp-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut http = MockHttp::new();
        http.bytes = b"<html>error</html>".to_vec();
        let url = "https://gmedia.playstation.com/is/image/SIEPDC/astro-bot-wallpaper-4k-desktop-01-en-06sep24";
        assert!(matches!(fetch_cached(&http, &dir, url), Err(ProviderError::BadData(_))));
        assert!(!dir.join(cache_path(&dir, url).file_name().unwrap()).exists());
    }

    #[test]
    fn carpeta_temas_real_lee_fondos_raiz_e_ignora_marcos_y_originales() {
        let dir = std::env::temp_dir().join(format!("np-wp-temas-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("marcos").join("astro-bot")).unwrap();
        std::fs::create_dir_all(dir.join("originales")).unwrap();

        std::fs::write(dir.join("marcos").join("astro-bot").join("frame.png"), minimal_png(1376, 768)).unwrap();
        std::fs::write(dir.join("originales").join("God of War raw.png"), minimal_png(3840, 2160)).unwrap();

        std::fs::write(dir.join("Bloodborne.jpg"), minimal_jpeg(1920, 1080)).unwrap();
        std::fs::write(dir.join("God of War.jpg"), minimal_jpeg(3840, 2160)).unwrap();
        std::fs::write(dir.join("PS1 Clásico.png"), minimal_png(2560, 1440)).unwrap();
        std::fs::write(dir.join("Tears of the Kingdom.png"), minimal_png(3840, 2160)).unwrap();
        std::fs::write(dir.join("README.txt"), b"ignorar").unwrap();

        let items = list_local(&dir);
        let nombres: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(
            nombres,
            vec!["Bloodborne", "God of War", "PS1 Clásico", "Tears of the Kingdom"]
        );
        assert_eq!((items[0].width, items[0].height), (1920, 1080));
        assert_eq!((items[1].width, items[1].height), (3840, 2160));
        assert_eq!((items[2].width, items[2].height), (2560, 1440));
        assert!(items.iter().all(|i| fits_target(i, Target::Desktop)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalogo_completo_de_40_temas_por_plataforma() {
        assert_eq!(THEME_CATALOG.len(), 40);
        let ps = THEME_CATALOG.iter().filter(|t| t.platform == ThemePlatform::PlayStation).count();
        let nin = THEME_CATALOG.iter().filter(|t| t.platform == ThemePlatform::Nintendo).count();
        let retro = THEME_CATALOG.iter().filter(|t| t.platform == ThemePlatform::Retro).count();
        let multi = THEME_CATALOG.iter().filter(|t| t.platform == ThemePlatform::Multi).count();
        assert_eq!((ps, nin, retro, multi), (12, 10, 8, 10));
        let ids: std::collections::HashSet<&str> = THEME_CATALOG.iter().map(|t| t.id).collect();
        assert_eq!(ids.len(), 40);
        let with_frames = THEME_CATALOG.iter().filter(|t| t.frame_id.is_some()).count();
        assert_eq!(with_frames, 35);
        assert_eq!(theme_by_id("god-of-war").unwrap().query, "God of War Ragnarok");
        assert_eq!(theme_by_id("zelda-totk").unwrap().query, "The Legend of Zelda Tears of the Kingdom");
        assert_eq!(theme_by_id("ps1").unwrap().query, "PlayStation 1 Classic");
        assert_eq!(theme_by_id("ps1-clasico").unwrap().id, "ps1");
        assert_eq!(theme_by_id("resident-evil").unwrap().query, "Resident Evil 4");
        assert_eq!(theme_by_id("persona-5").unwrap().query, "Persona 5 Royal");
        assert!(AlphaCoders.search_url("Metroid Dread").contains("Metroid+Dread"));
        assert!(!AlphaCoders.search_url("Metroid Dread").contains("playstation"));
    }

    #[test]
    fn descarga_arte_oficial_steam_prioriza_library_hero_y_pasa_a_header() {
        let dir = std::env::temp_dir().join(format!("np-wp-steam-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let gow = theme_by_id("god-of-war").unwrap();
        let mut http = MockHttp::new();
        http.texts.insert(
            steam_storesearch_url(gow.query),
            Ok(r#"{"total":1,"items":[{"id":2322010,"name":"God of War Ragnarök"}]}"#.into()),
        );
        let [hero, bg, header] = steam_art_urls(2322010);
        // Steam devuelve un banner válido, pero no es un fondo Full HD.
        http.bytes_by_url.insert(hero, Ok(minimal_jpeg(1920, 620)));
        http.bytes_by_url.insert(bg, Ok(b"<html>not found</html>".to_vec()));
        let expected_jpg = minimal_jpeg(1920, 1080);
        http.bytes_by_url.insert(header, Ok(expected_jpg.clone()));

        let path = download_theme_wallpaper(&http, gow, &dir).unwrap();
        assert_eq!(path, dir.join("god-of-war.jpg"));
        assert_eq!(std::fs::read(&path).unwrap(), expected_jpg);
        assert_eq!(existing_theme_wallpaper(&dir, "god-of-war").as_deref(), Some(path.as_path()));
        assert_eq!(http.calls.get(), 4); // storesearch + 3 URLs hasta acertar header.jpg

        let original = minimal_jpeg(1920, 620);
        std::fs::write(&path, &original).unwrap();
        assert!(theme_wallpaper_needs_upgrade(&path));
        let upgraded = download_theme_wallpaper(&http, gow, &dir).unwrap();
        assert_eq!(upgraded, dir.join("god-of-war.hd.jpg"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(existing_theme_wallpaper(&dir, gow.id), Some(upgraded));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_wallhaven_cuando_no_existe_en_steam_y_reporta_errores() {
        let dir = std::env::temp_dir().join(format!("np-wp-wh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let zelda = theme_by_id("zelda-totk").unwrap();
        let mut http = MockHttp::new();
        http.texts.insert(steam_storesearch_url(zelda.query), Ok(r#"{"total":0,"items":[]}"#.into()));
        let wh_img = "https://w.wallhaven.cc/full/ex/wallhaven-ex9988.jpg";
        http.texts.insert(
            wallhaven_search_url(zelda.query),
            Ok(format!(r#"{{"data":[{{"id":"ex9988","path":"{wh_img}"}}]}}"#)),
        );
        let expected_jpg = minimal_jpeg(3840, 2160);
        http.bytes_by_url.insert(wh_img.into(), Ok(expected_jpg.clone()));

        let path = download_theme_wallpaper(&http, zelda, &dir).unwrap();
        assert_eq!(path, dir.join("zelda-totk.jpg"));
        assert_eq!(std::fs::read(&path).unwrap(), expected_jpg);

        // Si ambos fallan, el error explica Steam y Wallhaven (codigo HTTP incluido)
        std::fs::remove_file(&path).unwrap();
        let mut http_err = MockHttp::new();
        http_err.texts.insert(steam_storesearch_url(zelda.query), Ok(r#"{"items":[]}"#.into()));
        http_err.texts.insert(wallhaven_search_url(zelda.query), Err(HttpError::Status(429)));
        let err = download_theme_wallpaper(&http_err, zelda, &dir).unwrap_err().to_string();
        assert!(err.contains("Steam: sin resultados"), "{err}");
        assert!(err.contains("HTTP 429"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
