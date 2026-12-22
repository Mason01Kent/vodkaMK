//! Native mods: every `.dll` and `.asi` in the `mods` folder beside
//! `vodka.exe` (and in `LARP_MODS_DIR`, when set) is loaded before the title
//! starts. Ported from LarpCity's `apps/larp/src/mods.rs` (the `mods\`
//! loader; its MFG Unlocker, `winmm.dll` and host-name parts are not part of
//! this port). `LARP_NO_MODS=1` turns it off, and `LARP_MODS_DIR_ONLY=1`
//! restricts loading to `LARP_MODS_DIR` alone (skipping `mods\` beside the
//! executable).
//!
//! With Auto, `LARP_ULTRAWIDE=1` enables VI-Ultrawide by outcome
//! (github.com/outcome/VI-Ultrawide) with options from `ultrawide\uw-options.ini`.
//! Explicit sizes always bypass the ini and use patches only for unlisted sizes.
//!
//! The `.asi` files beside a plugin host ([`ASI_HOSTS`], ViceHook) are left
//! to that host, which loads them itself once it has loaded; if it fails to
//! load, they are loaded here as without it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Plugin hosts that load the `.asi` files beside them themselves.
const ASI_HOSTS: &[&str] = &["vicehook.dll"];

/// What happened to one mod file in [`load_folders`].
#[derive(Debug, PartialEq, Eq)]
enum ModEvent {
    /// Loaded.
    Loaded(PathBuf),
    /// `LoadLibraryW` failed with this Windows error.
    Failed(PathBuf, u32),
    /// An `.asi` beside a plugin host that loaded: the host loads it. Loaded
    /// here as well, it would run twice, or fail with error 126 when it sorts
    /// before the host DLL it imports.
    LeftToHost { asi: PathBuf, host: PathBuf },
    /// Not loaded: the file `kept`, in an earlier folder, has the same name.
    Duplicate { skipped: PathBuf, kept: PathBuf },
}

#[cfg(windows)]
fn load_library(path: &Path) -> Result<(), u32> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut std::ffi::c_void;
        fn GetLastError() -> u32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: a NUL-terminated UTF-16 path; the module stays loaded for the process.
    let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
    if handle.is_null() {
        // SAFETY: plain query of this thread's last error.
        Err(unsafe { GetLastError() })
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn load_library(_path: &Path) -> Result<(), u32> {
    Err(0)
}

/// What a `LoadLibraryW` error means for someone who installed the mod. Empty for a code whose
/// number says as much as we could.
fn meaning(code: u32) -> &'static str {
    match code {
        5 => "Windows denied access to the file",
        126 => "a DLL it needs was not found",
        127 => "a DLL it needs is another version, without a function it uses",
        193 => "the file is damaged or is not a 64-bit Windows DLL",
        225 | 226 => "the antivirus blocked it",
        1114 => "the mod's own start-up code failed",
        1260 | 4551 => "a Windows security policy blocked it",
        1455 => "Windows is out of memory, or its page file is too small",
        _ => "",
    }
}

/// The DLLs `mod_file` names that `there` does not find. Error 126 does not say which DLL is
/// missing. Empty if the file cannot be read as a DLL, or if the missing one is a DLL's of a
/// DLL's. Windows' API sets are left out: they are names, not files.
fn missing_dlls(mod_file: &Path, there: impl Fn(&str) -> bool) -> Vec<String> {
    let Ok(bytes) = std::fs::read(mod_file) else { return Vec::new() };
    let Ok(image) = larp_pe::ImageInfo::parse(&bytes) else { return Vec::new() };
    let set = |dll: &str| ["api-ms-", "ext-ms-"].iter().any(|p| dll.get(..p.len()).is_some_and(|s| s.eq_ignore_ascii_case(p)));
    image.imports.into_iter().map(|m| m.dll).filter(|dll| !set(dll) && !there(dll)).collect()
}

/// Whether Windows finds `dll` for a mod loaded by its path: loaded already, or in one of the
/// folders it looks in. The mod's own folder is not one of them.
#[cfg(windows)]
fn windows_finds(dll: &str) -> bool {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut std::ffi::c_void;
    }
    let wide: Vec<u16> = std::ffi::OsStr::new(dll).encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: a NUL-terminated UTF-16 name; the handle is only compared with null.
    if !unsafe { GetModuleHandleW(wide.as_ptr()) }.is_null() {
        return true;
    }
    let beside = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    let system = std::env::var_os("SystemRoot").map(PathBuf::from);
    beside
        .into_iter()
        .chain(system.iter().flat_map(|root| [root.join("System32"), root.clone()]))
        .chain(std::env::current_dir().ok())
        .chain(std::env::var_os("PATH").iter().flat_map(std::env::split_paths))
        .any(|dir| dir.join(dll).is_file())
}

#[cfg(not(windows))]
fn windows_finds(_dll: &str) -> bool {
    true
}

/// Why `mod_file` did not load, in words, with the DLLs to look for. One that lies beside the
/// mod is told where it belongs.
fn failure(mod_file: &Path, code: u32, there: impl Fn(&str) -> bool) -> String {
    let mut text = match meaning(code) {
        "" => format!("Windows error {code}"),
        words => format!("{words} (Windows error {code})"),
    };
    if code == 126 {
        for dll in missing_dlls(mod_file, there) {
            let beside = mod_file.with_file_name(&dll).is_file();
            text.push_str(&format!("; missing: {dll}"));
            if beside {
                text.push_str(", which is beside the mod but has to be beside vodka.exe");
            }
        }
    }
    text
}

/// The `.dll` and `.asi` files in `dir`.
fn folder_mods(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(dir)?;
    Ok(entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && (has_ext(p, "dll") || has_ext(p, "asi")))
        .collect())
}

/// Whether a mods folder that could not be read is worth a warning. There being no `mods` folder
/// beside the runner is usual. The one `LARP_MODS_DIR` names (`named`) was asked for.
fn folder_matters(named: bool, error: std::io::ErrorKind) -> bool {
    named || error != std::io::ErrorKind::NotFound
}

fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn file_stem(path: &Path) -> String {
    path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Loads the mods of `folders` (each one's `.dll` and `.asi` files, the
/// folders in search order) with `load`, by file name within a folder, a file
/// name already seen in an earlier folder skipped, and tells `event` what
/// happened to each. In a folder with a plugin host, the `.asi` files wait
/// for the host's result: left to the host once it has loaded, else loaded
/// after it, as without a host.
fn load_folders(folders: Vec<Vec<PathBuf>>, mut load: impl FnMut(&Path) -> Result<(), u32>, mut event: impl FnMut(ModEvent)) {
    let lower = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase());
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    let mut load_one = |path: PathBuf, event: &mut dyn FnMut(ModEvent)| -> bool {
        match load(&path) {
            Ok(()) => {
                event(ModEvent::Loaded(path));
                true
            }
            Err(code) => {
                event(ModEvent::Failed(path, code));
                false
            }
        }
    };
    for mut files in folders {
        files.sort();
        let host = files
            .iter()
            .find(|p| lower(p).is_some_and(|n| ASI_HOSTS.contains(&n.as_str()) && !seen.contains_key(&n)))
            .cloned();
        let mut waiting: Vec<PathBuf> = Vec::new();
        let mut host_loaded = false;
        for path in files {
            let Some(name) = lower(&path) else { continue };
            if let Some(kept) = seen.get(&name) {
                event(ModEvent::Duplicate { skipped: path, kept: kept.clone() });
                continue;
            }
            seen.insert(name, path.clone());
            if host.is_some() && has_ext(&path, "asi") {
                waiting.push(path);
            } else if host.as_ref() == Some(&path) {
                host_loaded = load_one(path, &mut event);
            } else {
                load_one(path, &mut event);
            }
        }
        for asi in waiting {
            match &host {
                Some(host) if host_loaded => event(ModEvent::LeftToHost { asi, host: host.clone() }),
                _ => {
                    load_one(asi, &mut event);
                }
            }
        }
    }
}

fn mod_dirs() -> Vec<PathBuf> {
    mod_dirs_from(
        std::env::var_os("LARP_MODS_DIR").map(PathBuf::from),
        std::env::var("LARP_MODS_DIR_ONLY").is_ok_and(|v| v.trim() == "1"),
        std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join("mods"))),
    )
}

/// Search the configured folder first. Exclusive mode needs a nonempty
/// override, otherwise keep loading mods beside the executable.
fn mod_dirs_from(env_dir: Option<PathBuf>, only: bool, exe_mods: Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = env_dir.filter(|dir| !dir.as_os_str().is_empty()) {
        dirs.push(dir);
        if only {
            return dirs;
        }
    }
    if let Some(dir) = exe_mods {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Pending resolution patches. The title can still report a listed size
/// when the mod renders to a different output and UI target.
#[derive(Clone, Copy)]
pub struct UltrawideTarget {
    pub output: (u32, u32),
    pub ui: (u32, u32),
    pub hosted: bool,
}

static ULTRAWIDE_TARGET: std::sync::OnceLock<UltrawideTarget> = std::sync::OnceLock::new();

pub fn ultrawide_target() -> Option<UltrawideTarget> {
    ULTRAWIDE_TARGET.get().copied()
}

#[derive(Debug, PartialEq, Eq)]
enum ResolutionPath {
    Title,
    Hosted((u32, u32)),
    Ini,
}

fn resolution_path(requested: Option<(u32, u32)>, toggled: bool) -> ResolutionPath {
    match requested {
        Some((w, h)) if larp_game::settings::title_lists(w, h) => {
            if toggled {
                tracing::info!("explicit {w}x{h}: Ultrawide toggle ignored");
            }
            ResolutionPath::Title
        }
        Some(size) => ResolutionPath::Hosted(size),
        None if toggled => ResolutionPath::Ini,
        None => ResolutionPath::Title,
    }
}

/// Start only the patches needed by the selected output. Hosted sizes leave
/// heap, page pool and back-buffer sizing to the runtime.
pub fn start_ultrawide(game_dir: Option<&Path>) {
    let toggled = std::env::var("LARP_ULTRAWIDE").is_ok_and(|v| v.trim() == "1");
    let custom = match resolution_path(requested_resolution(), toggled) {
        ResolutionPath::Title => return,
        ResolutionPath::Hosted(size) => Some(size),
        ResolutionPath::Ini => None,
    };
    let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join("ultrawide"))) else {
        return;
    };
    let started = larp_ultrawide::start_at(dir, game_dir.map(Path::to_path_buf), custom);
    if started.patching
        && let Some(output) = started.res
    {
        let _ = ULTRAWIDE_TARGET.set(UltrawideTarget {
            output,
            ui: started.ui.unwrap_or(output),
            hosted: started.hosted,
        });
        larp_hle::settings::any_size_patches(larp_ultrawide::settle);
    }
    let res = started.res.map_or("the title's own".to_string(), |(w, h)| format!("{w}x{h}"));
    tracing::info!(res = %res, patching = started.patching, toggled, hosted = started.hosted, "ultrawide on");
    match custom {
        Some(_) => eprintln!(
            "Resolution {res} requests the built-in VI-Ultrawide patches by outcome. This preset ignores uw-options.ini."
        ),
        None => eprintln!(
            "Ultrawide on (VI-Ultrawide by outcome): {res} resolution; options in {}.",
            started.ini.display()
        ),
    }
}

fn requested_resolution() -> Option<(u32, u32)> {
    larp_game::settings::output_choice(&std::env::var("LARP_RESOLUTION").ok()?)
}

/// Loads the `.dll` and `.asi` mods ([`mod_dirs`], [`load_folders`]), unless
/// `LARP_NO_MODS=1`.
pub fn load_mods() {
    if std::env::var("LARP_NO_MODS").is_ok_and(|v| v.trim() == "1") {
        tracing::info!("mods: off (LARP_NO_MODS=1)");
        return;
    }
    let named = std::env::var_os("LARP_MODS_DIR").map(PathBuf::from);
    let mut folders: Vec<Vec<PathBuf>> = Vec::new();
    for dir in mod_dirs() {
        match folder_mods(&dir) {
            Ok(mods) => folders.push(mods),
            Err(error) if folder_matters(named.as_ref() == Some(&dir), error.kind()) => {
                tracing::warn!(folder = %dir.display(), %error, "mods folder not read");
                eprintln!("Mods folder {} was not read ({error}): none of its mods are loaded.", dir.display());
            }
            Err(_) => {}
        }
    }
    load_folders(folders, load_library, |event| match event {
        ModEvent::Loaded(dll) => {
            let name = file_stem(&dll);
            tracing::info!(mod_name = %name, path = %dll.display(), "mod loaded");
            eprintln!("Mod {name} loaded ({}).", dll.display());
        }
        ModEvent::Failed(dll, code) => {
            let name = file_stem(&dll);
            let why = failure(&dll, code, windows_finds);
            tracing::warn!(mod_name = %name, path = %dll.display(), error = code, %why, "mod failed to load");
            eprintln!("Mod {name} did not load: {why}. Running without it.");
        }
        ModEvent::LeftToHost { asi, host } => {
            let name = file_stem(&asi);
            let host_file = host.file_name().unwrap_or_default().to_string_lossy();
            tracing::info!(mod_name = %name, path = %asi.display(), host = %host.display(), "mod left to its plugin host");
            eprintln!("Mod {name}: left to {host_file}, which loads the .asi files beside it.");
        }
        ModEvent::Duplicate { skipped, kept } => {
            let name = file_stem(&skipped);
            tracing::warn!(mod_name = %name, path = %skipped.display(), kept = %kept.display(), "mod skipped: another has its name");
            eprintln!("Mod {name}: {} is not loaded, because {} has the same name.", skipped.display(), kept.display());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{ModEvent, failure, folder_matters, folder_mods, load_folders, missing_dlls, mod_dirs_from};
    use std::path::PathBuf;

    #[test]
    fn explicit_resolution_takes_precedence_over_ultrawide_options() {
        use super::{ResolutionPath::*, resolution_path};
        for toggled in [false, true] {
            assert_eq!(resolution_path(Some((2560, 1440)), toggled), Title);
            for size in [(3440, 1440), (2560, 1080)] {
                assert_eq!(resolution_path(Some(size), toggled), Hosted(size));
            }
        }
        assert_eq!(resolution_path(None, true), Ini);
        assert_eq!(resolution_path(None, false), Title);
    }

    #[test]
    fn configured_mods_precede_executable_mods_without_duplicates() {
        let dirs = |dir: &str| mod_dirs_from(Some(dir.into()), false, Some("mods".into()));
        assert_eq!(dirs("custom"), [PathBuf::from("custom"), PathBuf::from("mods")]);
        assert_eq!(dirs("mods"), [PathBuf::from("mods")]);
    }

    #[test]
    fn exclusive_mods_skip_executable_mods() {
        assert_eq!(mod_dirs_from(Some("custom".into()), true, Some("mods".into())), [PathBuf::from("custom")]);
    }

    #[test]
    fn exclusive_mods_need_a_nonempty_override() {
        for dir in [None, Some(PathBuf::new())] {
            assert_eq!(mod_dirs_from(dir, true, Some("mods".into())), [PathBuf::from("mods")]);
        }
        assert!(mod_dirs_from(None, true, None).is_empty());
    }

    fn run(folders: Vec<Vec<&str>>, fail: &[&str]) -> Vec<ModEvent> {
        let folders = folders.into_iter().map(|f| f.into_iter().map(PathBuf::from).collect()).collect();
        let mut events = Vec::new();
        load_folders(
            folders,
            |p| if fail.iter().any(|f| p.ends_with(f)) { Err(126) } else { Ok(()) },
            |e| events.push(e),
        );
        events
    }

    #[test]
    fn loads_dlls_and_asis_and_skips_duplicate_names() {
        let events = run(vec![vec!["a/menu.dll", "a/trainer.asi"], vec!["b/MENU.dll", "b/other.dll"]], &[]);
        assert_eq!(
            events,
            vec![
                ModEvent::Loaded("a/menu.dll".into()),
                ModEvent::Loaded("a/trainer.asi".into()),
                ModEvent::Duplicate { skipped: "b/MENU.dll".into(), kept: "a/menu.dll".into() },
                ModEvent::Loaded("b/other.dll".into()),
            ]
        );
    }

    #[test]
    fn a_failure_is_told_in_words_and_keeps_its_number() {
        let file = std::path::Path::new("no such folder/menu.dll");
        assert_eq!(failure(file, 193, |_| true), "the file is damaged or is not a 64-bit Windows DLL (Windows error 193)");
        assert_eq!(failure(file, 126, |_| false), "a DLL it needs was not found (Windows error 126)");
        assert_eq!(failure(file, 9999, |_| true), "Windows error 9999");
    }

    /// This test's own program: a PE file with imports, on every Windows machine that runs it.
    #[cfg(windows)]
    #[test]
    fn a_missing_dll_is_named_and_told_where_it_belongs() {
        let program = std::env::current_exe().unwrap();
        let all = missing_dlls(&program, |_| false);
        assert!(all.iter().any(|dll| dll.eq_ignore_ascii_case("kernel32.dll")), "{all:?}");
        assert!(!all.iter().any(|dll| dll.to_ascii_lowercase().starts_with("api-ms-")), "{all:?}");
        assert!(missing_dlls(&program, |_| true).is_empty());
        assert!(missing_dlls(&program, super::windows_finds).is_empty(), "it runs, so all of them are found");

        let dir = std::env::temp_dir().join(format!("larp-mods-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let menu = dir.join("menu.dll");
        std::fs::copy(&program, &menu).unwrap();
        let kernel = |dll: &str| !dll.eq_ignore_ascii_case("kernel32.dll");
        let apart = failure(&menu, 126, kernel);
        std::fs::write(dir.join("kernel32.dll"), b"").unwrap();
        let beside = failure(&menu, 126, kernel);
        let listed = folder_mods(&dir).unwrap().len();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(apart.to_ascii_lowercase().ends_with("; missing: kernel32.dll"), "{apart}");
        assert!(beside.ends_with("which is beside the mod but has to be beside vodka.exe"), "{beside}");
        assert_eq!(listed, 2);
        // Another error does not ask for DLLs.
        assert!(!failure(&program, 1114, |_| false).contains("missing"));
    }

    #[test]
    fn a_folder_asked_for_by_name_is_missed_and_the_usual_one_is_not() {
        use std::io::ErrorKind::{NotFound, PermissionDenied};
        assert_eq!(folder_mods(std::path::Path::new("no such folder")).unwrap_err().kind(), NotFound);
        assert!(!folder_matters(false, NotFound));
        assert!(folder_matters(true, NotFound));
        assert!(folder_matters(false, PermissionDenied));
    }

    #[test]
    fn asis_beside_vicehook_are_left_to_it_unless_it_fails() {
        let events = run(vec![vec!["m/x.asi", "m/ViceHook.dll"]], &[]);
        assert_eq!(
            events,
            vec![
                ModEvent::Loaded("m/ViceHook.dll".into()),
                ModEvent::LeftToHost { asi: "m/x.asi".into(), host: "m/ViceHook.dll".into() },
            ]
        );
        let events = run(vec![vec!["m/x.asi", "m/ViceHook.dll"]], &["ViceHook.dll"]);
        assert_eq!(
            events,
            vec![ModEvent::Failed("m/ViceHook.dll".into(), 126), ModEvent::Loaded("m/x.asi".into())]
        );
    }
}
