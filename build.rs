//! Build script: embed the git commit (with a `-dirty` marker) for the run
//! log header, so every logged error can be traced to an exact source state.
//! Degrades to "unknown" outside a git checkout.

use std::process::Command;

fn main() {
    let sha = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let dirty = Command::new("git")
        .args(["diff", "--quiet", "HEAD"])
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(false);
    let commit = if dirty { format!("{sha}-dirty") } else { sha };
    println!("cargo:rustc-env=PAPYFETCH_COMMIT={commit}");
    println!("cargo:rerun-if-changed=.git/HEAD");

    // Embed the application icon into the Windows executable. Windows requires
    // the .ico format for exe icons, so we embed the multi-size favicon; the
    // transparent PNG / SVG in assets/ are the source art used by the GUI and
    // README. Non-fatal: a missing resource compiler only skips the icon.
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/papyfetch_favicon.ico");
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/papyfetch_favicon.ico");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon embed skipped: {e}");
        }
    }
}
