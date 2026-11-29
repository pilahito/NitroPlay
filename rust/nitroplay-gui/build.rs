use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

fn find_themes_source() -> Option<PathBuf> {
    let direct = PathBuf::from(r"C:\Users\David\Downloads\temas");
    if direct.is_dir() {
        return Some(direct);
    }
    std::env::var_os("USERPROFILE")
        .map(|u| PathBuf::from(u).join("Downloads").join("temas"))
        .filter(|p| p.is_dir())
}

fn is_ignored_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case("originales")
        || name.eq_ignore_ascii_case(".git")
        || name.eq_ignore_ascii_case("__MACOSX")
}

fn is_image_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "webp"))
            .unwrap_or(false)
}

fn is_theme_wallpaper(name: &str) -> bool {
    match name.rsplit_once('.') {
        Some(("wallpaper", ext)) => matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "webp"),
        _ => false,
    }
}

fn add_file<W: Write + std::io::Seek>(
    zip: &mut zip::ZipWriter<W>,
    opts: zip::write::SimpleFileOptions,
    entry_name: &str,
    src_path: &Path,
) {
    if let Ok(bytes) = std::fs::read(src_path) {
        if zip.start_file(entry_name, opts).is_ok() {
            let _ = zip.write_all(&bytes);
            println!("cargo:rerun-if-changed={}", src_path.display());
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR no definido"));
    let out_zip = out_dir.join("default-themes.zip");
    let file = File::create(&out_zip).expect("no se pudo crear default-themes.zip");
    let mut zip = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

    if let Some(src) = find_themes_source() {
        println!("cargo:rerun-if-changed={}", src.display());

        let marcos_dir = src.join("marcos");
        if marcos_dir.is_dir() {
            println!("cargo:rerun-if-changed={}", marcos_dir.display());
            if let Ok(rd) = std::fs::read_dir(&marcos_dir) {
                let mut dirs: Vec<_> = rd.flatten().collect();
                dirs.sort_by_key(|e| e.file_name());
                for entry in dirs {
                    let tdir = entry.path();
                    let id = entry.file_name().to_string_lossy().into_owned();
                    if !tdir.is_dir() || is_ignored_dir(&id) {
                        continue;
                    }
                    let frame = tdir.join("frame.png");
                    let theme = tdir.join("theme.json");
                    if frame.is_file() && theme.is_file() {
                        add_file(&mut zip, opts, &format!("marcos/{id}/frame.png"), &frame);
                        add_file(&mut zip, opts, &format!("marcos/{id}/theme.json"), &theme);
                        if let Ok(trd) = std::fs::read_dir(&tdir) {
                            let mut subfiles: Vec<_> = trd.flatten().collect();
                            subfiles.sort_by_key(|e| e.file_name());
                            for sf in subfiles {
                                let sp = sf.path();
                                let fname = sf.file_name().to_string_lossy().into_owned();
                                if sp.is_file() && is_theme_wallpaper(&fname) {
                                    add_file(&mut zip, opts, &format!("marcos/{id}/{fname}"), &sp);
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Ok(rd) = std::fs::read_dir(&src) {
            let mut root_files: Vec<_> = rd.flatten().collect();
            root_files.sort_by_key(|e| e.file_name());
            for entry in root_files {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() || is_ignored_dir(&name) {
                    continue;
                }
                if name.eq_ignore_ascii_case("README.txt") || name.eq_ignore_ascii_case("catalog.json") {
                    continue;
                }
                if is_image_file(&path) {
                    add_file(&mut zip, opts, &name, &path);
                }
            }
        }
    }

    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let assets_marcos = manifest_dir.join("assets").join("marcos");
    if assets_marcos.is_dir() {
        println!("cargo:rerun-if-changed={}", assets_marcos.display());
        if let Ok(rd) = std::fs::read_dir(&assets_marcos) {
            let mut dirs: Vec<_> = rd.flatten().collect();
            dirs.sort_by_key(|e| e.file_name());
            for entry in dirs {
                let tdir = entry.path();
                let id = entry.file_name().to_string_lossy().into_owned();
                if !tdir.is_dir() || is_ignored_dir(&id) {
                    continue;
                }
                let frame = tdir.join("frame.png");
                let theme = tdir.join("theme.json");
                if frame.is_file() && theme.is_file() {
                    add_file(&mut zip, opts, &format!("marcos/{id}/frame.png"), &frame);
                    add_file(&mut zip, opts, &format!("marcos/{id}/theme.json"), &theme);
                }
            }
        }
    }

    let assets_fondos = manifest_dir.join("assets").join("fondos");
    if assets_fondos.is_dir() {
        println!("cargo:rerun-if-changed={}", assets_fondos.display());
        if let Ok(rd) = std::fs::read_dir(&assets_fondos) {
            let mut imgs: Vec<_> = rd.flatten().collect();
            imgs.sort_by_key(|e| e.file_name());
            for entry in imgs {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_file() && !is_ignored_dir(&name) && is_image_file(&path) {
                    add_file(&mut zip, opts, &format!("fondos/{name}"), &path);
                }
            }
        }
    }

    zip.finish().expect("no se pudo cerrar default-themes.zip");
}
