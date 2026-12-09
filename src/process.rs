//! Dummy game management: copy the runner template into `games/<app_id>/...`,
//! launch it, stop it. (Ported from the old Tauri backend, without Tauri.)

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

/// An executable entry from the game list, split into folder + filename.
#[derive(Debug, Clone)]
pub struct ExeSpec {
    /// Relative folder inside the game directory ("" if none), `/`-separated.
    pub dir: String,
    pub filename: String,
}

impl ExeSpec {
    /// Splits `bin/win64/game.exe` into dir + filename. Rejects anything that
    /// could escape the game folder (the list comes from the network).
    pub fn from_name(name: &str) -> Option<Self> {
        let parts: Vec<&str> = name.split(['\\', '/']).collect();
        let (filename, dirs) = parts.split_last()?;
        if filename.is_empty() || *filename == ".." || *filename == "." {
            return None;
        }
        if dirs.iter().any(|d| d.is_empty() || *d == ".." || *d == "." || d.contains(':')) {
            return None;
        }
        Some(Self { dir: dirs.join("/"), filename: filename.to_string() })
    }
}

fn app_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

fn runner_resource_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "src-win.exe"
    } else if cfg!(target_os = "macos") {
        "src-darwin"
    } else {
        "src-linux"
    }
}

/// `data/<runner>` next to the executable (same layout the Tauri bundle used),
/// falling back to `./data/<runner>` for `cargo run` during development.
fn runner_template() -> Result<PathBuf, String> {
    let name = runner_resource_name();
    let candidates = [app_dir().join("data").join(name), PathBuf::from("data").join(name)];
    candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .ok_or_else(|| format!("Runner template '{name}' not found in ./data next to the executable"))
}

fn valid_app_id(app_id: &str) -> Result<(), String> {
    if !app_id.is_empty() && app_id.bytes().all(|b| b.is_ascii_digit()) {
        Ok(())
    } else {
        Err(format!("Invalid app id: {app_id:?}"))
    }
}

fn game_folder(app_id: &str, spec: &ExeSpec) -> PathBuf {
    let mut p = app_dir().join("games").join(app_id);
    for seg in spec.dir.split('/').filter(|s| !s.is_empty()) {
        p.push(seg);
    }
    p
}

fn is_app_bundle(filename: &str) -> bool {
    cfg!(target_os = "macos") && filename.ends_with(".app")
}

fn bundle_binary_name(app_name: &str) -> String {
    app_name.strip_suffix(".app").unwrap_or(app_name).to_string()
}

pub fn is_installed(app_id: &str, spec: &ExeSpec) -> bool {
    game_folder(app_id, spec).join(&spec.filename).exists()
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)
        .map_err(|e| format!("Failed to read permissions: {e}"))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).map_err(|e| format!("Failed to set permissions: {e}"))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

fn make_macos_app_bundle(
    bundle_path: &Path,
    app_name: &str,
    display_name: &str,
    template: &Path,
) -> Result<PathBuf, String> {
    let binary_name = bundle_binary_name(app_name);
    let macos_dir = bundle_path.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir).map_err(|e| format!("Failed to create bundle dirs: {e}"))?;

    let target = macos_dir.join(&binary_name);
    fs::copy(template, &target).map_err(|e| format!("Failed to copy runner: {e}"))?;
    make_executable(&target)?;

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDisplayName</key>
    <string>{display_name}</string>
    <key>CFBundleExecutable</key>
    <string>{binary_name}</string>
    <key>CFBundleIdentifier</key>
    <string>me.markterence.discordquestcompleter.dummy</string>
    <key>CFBundleName</key>
    <string>{display_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
</dict>
</plist>
"#
    );
    fs::write(bundle_path.join("Contents/Info.plist"), plist)
        .map_err(|e| format!("Failed to write Info.plist: {e}"))?;
    Ok(target)
}

/// Creates the dummy executable (or macOS .app bundle) for a game.
pub fn install(app_id: &str, spec: &ExeSpec, display_name: &str) -> Result<PathBuf, String> {
    valid_app_id(app_id)?;
    let folder = game_folder(app_id, spec);
    fs::create_dir_all(&folder).map_err(|e| format!("Failed to create game folder: {e}"))?;
    let template = runner_template()?;

    if is_app_bundle(&spec.filename) {
        let name = if display_name.is_empty() { bundle_binary_name(&spec.filename) } else { display_name.to_string() };
        return make_macos_app_bundle(&folder.join(&spec.filename), &spec.filename, &name, &template);
    }

    let target = folder.join(&spec.filename);
    fs::copy(&template, &target).map_err(|e| format!("Failed to copy runner: {e}"))?;
    make_executable(&target)?;
    Ok(target)
}

/// Starts the dummy game. Returns a child handle when we own the process
/// (macOS app bundles go through `open`, so there is none).
pub fn launch(app_id: &str, spec: &ExeSpec, title: &str) -> Result<Option<Child>, String> {
    valid_app_id(app_id)?;
    let folder = game_folder(app_id, spec);

    if is_app_bundle(&spec.filename) {
        #[cfg(target_os = "macos")]
        {
            Command::new("open")
                .args(["-n", "-g", "-a"])
                .arg(folder.join(&spec.filename))
                .args(["--args", "--title", title])
                .spawn()
                .map_err(|e| format!("Failed to launch app bundle with open: {e}"))?;
            return Ok(None);
        }
        #[cfg(not(target_os = "macos"))]
        return Err("App bundle launches are only supported on macOS".into());
    }

    let mut cmd = Command::new(folder.join(&spec.filename));
    cmd.args(["--title", title]).current_dir(&folder);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn().map(Some).map_err(|e| format!("Failed to start process: {e}"))
}

/// Stops the dummy game: kills our child if we have one, otherwise falls back
/// to killing by process name.
pub fn stop(spec: &ExeSpec, child: Option<&mut Child>) -> Result<(), String> {
    if let Some(child) = child {
        if !is_app_bundle(&spec.filename) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(());
        }
    }
    kill_by_name(&spec.filename)
}

fn kill_by_name(filename: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let out = Command::new("taskkill")
            .args(["/F", "/IM", filename])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output()
            .map_err(|e| format!("Failed to execute taskkill: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!("Failed to stop process: {}", String::from_utf8_lossy(&out.stderr)))
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        // macOS .app bundles: match the binary inside Contents/MacOS; otherwise by name.
        let mut args: Vec<String> = Vec::new();
        if is_app_bundle(filename) {
            args.extend(["-f".into(), format!("{filename}/Contents/MacOS")]);
        } else if cfg!(target_os = "macos") {
            args.extend(["-x".into(), filename.to_string()]);
        } else {
            args.extend(["-f".into(), filename.to_string()]);
        }
        let out = Command::new("pkill")
            .args(&args)
            .output()
            .map_err(|e| format!("Failed to execute pkill: {e}"))?;
        // pkill exits 1 when nothing matched, which is fine.
        if out.status.success() || out.status.code() == Some(1) {
            Ok(())
        } else {
            Err(format!("Failed to stop process: {}", String::from_utf8_lossy(&out.stderr)))
        }
    }
}
