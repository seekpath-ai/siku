use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock};

use pdfium_render::prelude::Pdfium;

/// Serializes every pdfium call in the process.
///
/// pdfium keeps process-global state (font and loader caches) and is not safe
/// to drive from several threads at once: two extractions running concurrently
/// corrupt the heap. That shows up as SIGSEGV or `free(): invalid pointer`,
/// reproduced by running the corpus regression tests in parallel — which is
/// exactly what importing two PDFs at once, or rendering a thumbnail while an
/// import is running, does in the app.
///
/// The guard must cover the whole load + read, not just the binding: the
/// corruption comes from concurrent document access.
///
/// NEVER call a function that takes this guard from inside a critical section —
/// `std::sync::Mutex` is not reentrant.
static PDFIUM_LOCK: Mutex<()> = Mutex::new(());

/// Hold this for the entire duration of any pdfium work.
pub fn pdfium_guard() -> MutexGuard<'static, ()> {
    PDFIUM_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Resource directory supplied by Tauri at startup. Tauri's resource map on
/// Linux installs `libpdfium.so` at the resource root (not next to the
/// executable), so the loader needs this explicit candidate.
static RESOURCE_DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn set_resource_dir(dir: PathBuf) {
    let _ = RESOURCE_DIR.set(dir);
}

/// Lazily bound, process-wide Pdfium instance.
///
/// pdfium-render only allows binding the dynamic library ONCE per process
/// (`bind_to_library` fails with `PdfiumLibraryBindingsAlreadyInitialized` on
/// the second call). Both the text extractor and the thumbnail renderer must
/// share this single instance instead of binding independently.
///
/// Lookup order — the bare library name alone only searches OS loader paths,
/// which never find our bundled copy:
/// 1. `SIKU_PDFIUM_PATH` env override (exact file path);
/// 2. next to the executable;
/// 3. `<exe dir>/bin/<lib>` — the actual installed layout (the bundle
///    resources map ships pdfium under `bin/`); relying on `<cwd>/bin`
///    alone made binding depend on HOW the app was launched (shortcut vs
///    autostart → different cwd → LoadLibrary error 126 even though the
///    file was right there);
/// 4. macOS only: `<app bundle>/Contents/Resources/<lib>` — a .app installs
///    resources away from the executable (Contents/MacOS), and macOS ships
///    one dylib per architecture (`libpdfium-arm64.dylib` /
///    `libpdfium-x64.dylib`) because a universal2 build cannot embed a
///    single fat dylib through the resources map;
/// 5. `<cwd>/bin/<lib>` (cargo dev/test run with src-tauri as CWD, where
///    bin/pdfium.dll / bin/libpdfium.so / bin/libpdfium-*.dylib live);
/// 6. Tauri's resource directory, and `<resource>/bin` — Linux installs the
///    bundled `libpdfium.so` at the resource root, unlike Windows;
/// 7. the OS default search (system-wide installs).
pub fn pdfium() -> Result<&'static Pdfium, String> {
    static INSTANCE: OnceLock<Result<Pdfium, String>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| {
            let lib_name = Pdfium::pdfium_platform_library_name();
            // macOS ships per-arch dylibs; a universal2 binary's slice picks
            // the matching one (cfg!(target_arch) is per-slice at compile
            // time). Other platforms carry a single library file.
            #[cfg(target_os = "macos")]
            let arch_lib_name: Option<&'static str> = Some(if cfg!(target_arch = "aarch64") {
                "libpdfium-arm64.dylib"
            } else {
                "libpdfium-x64.dylib"
            });
            #[cfg(not(target_os = "macos"))]
            let arch_lib_name: Option<&'static str> = None;

            let mut dirs: Vec<std::path::PathBuf> = Vec::new();
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    dirs.push(dir.to_path_buf());
                    dirs.push(dir.join("bin"));
                    // .app layout: Contents/MacOS/<exe> → Contents/Resources.
                    if let Some(resources) = dir
                        .parent()
                        .and_then(|contents| contents.parent())
                        .map(|contents| contents.join("Resources"))
                    {
                        dirs.push(resources);
                    }
                }
            }
            if let Ok(cwd) = std::env::current_dir() {
                dirs.push(cwd.join("bin"));
            }
            if let Some(resource_dir) = RESOURCE_DIR.get() {
                dirs.push(resource_dir.clone());
                dirs.push(resource_dir.join("bin"));
            }

            let mut candidates: Vec<std::path::PathBuf> = Vec::new();
            if let Ok(p) = std::env::var("SIKU_PDFIUM_PATH") {
                candidates.push(p.into());
            }
            for dir in &dirs {
                if let Some(arch) = arch_lib_name {
                    candidates.push(dir.join(arch));
                }
                candidates.push(dir.join(&lib_name));
            }
            for path in &candidates {
                if path.exists() {
                    match Pdfium::bind_to_library(path) {
                        Ok(b) => return Ok(Pdfium::new(b)),
                        Err(e) => {
                            tracing::warn!(path = %path.display(), error = %e, "pdfium bind failed; trying next candidate");
                        }
                    }
                }
            }
            // Last resort: the OS loader search. Report the tried paths on
            // failure — the raw LoadLibrary code (126) alone points at the
            // wrong place ("file not found" while it sits in bin\).
            match Pdfium::bind_to_library(&lib_name) {
                Ok(b) => Ok(Pdfium::new(b)),
                Err(e) => Err(format!(
                    "{e} (tried: {}; os default search)",
                    candidates
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        })
        .as_ref()
        .map_err(|e| format!("failed to bind pdfium library: {e}"))
}
