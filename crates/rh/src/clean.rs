//! `rh clean`: what the trash and the caches hold, and emptying them. It
//! shows what would go and asks first, every time.

use anyhow::{anyhow, Context, Result};
use rh_core::collect::space;
use rh_core::config::Config;
use rh_core::{human, paths};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Versions of each package pacman's cache keeps: the installed one and the
/// one before it, to go back to.
const KEEP: &str = "-k2";

pub fn clean(args: &[String]) -> Result<i32> {
    let kind = args.iter().find(|a| !a.starts_with('-'));
    let Some(kind) = kind.map(String::as_str) else {
        return list();
    };
    if !["trash", "packages", "orphans", "agent-storage"].contains(&kind) {
        return Err(anyhow!(
            "`rh clean` does not take `{kind}` (try `trash`, `packages`, `orphans` or `agent-storage`)"
        ));
    }
    if crate::cli::flag(args, "--window") {
        let rh = paths::rh().to_string_lossy().into_owned();
        crate::run::open_terminal(
            "roundhouse-clean",
            "Cleaning up, started from Roundhouse",
            &[rh, "clean".into(), kind.into(), "--pause".into()],
        )?;
        return Ok(0);
    }
    let done = match kind {
        "trash" => trash(&paths::trash_dir()),
        "orphans" => orphans(),
        "agent-storage" => agent_storage(),
        _ => packages(),
    };
    if crate::cli::flag(args, "--pause") {
        // The window closes with this process, so what went wrong is said
        // here.
        if let Err(e) = &done {
            eprintln!("rh: {e:#}");
        }
        println!("\nPress Enter to close this window.");
        let _ = std::io::stdin().read_line(&mut String::new());
        return Ok(done.unwrap_or(1));
    }
    done
}

fn list() -> Result<i32> {
    let found = space::reclaimable(&Config::load().0.storage.caches);
    if found.is_empty() {
        println!("The trash and the caches are empty.");
    }
    for r in &found {
        let how = match r.kind.as_str() {
            "trash" => "rh clean trash",
            "packages" => "rh clean packages",
            "agent-storage" => "rh clean agent-storage",
            _ => "",
        };
        println!(
            "{:<10} {:>10}  {:<40} {how}",
            r.kind,
            format!("{}{}", human(r.bytes), if r.partial { "+" } else { "" }),
            r.path
        );
    }
    Ok(0)
}

/// Asks in the terminal. Anything but a yes is a no, and so is having nobody
/// to ask.
fn agreed(question: &str) -> Result<bool> {
    // SAFETY: isatty only looks at the descriptor.
    if unsafe { libc::isatty(0) } != 1 {
        return Err(anyhow!(
            "this asks before it deletes, so it needs a terminal"
        ));
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut said = String::new();
    std::io::stdin().read_line(&mut said)?;
    Ok(matches!(
        said.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn counted(items: usize) -> String {
    format!("{items} item{}", if items == 1 { "" } else { "s" })
}

fn names(dir: &Path) -> Result<Vec<OsString>> {
    match std::fs::read_dir(dir) {
        Ok(l) => Ok(l.flatten().map(|e| e.file_name()).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", dir.display())),
    }
}

fn trash(dir: &Path) -> Result<i32> {
    let items = names(&dir.join("files"))?;
    if items.is_empty() {
        println!("The trash is empty.");
        return Ok(0);
    }
    if space::holds_a_mount(dir) {
        return Err(anyhow!(
            "a filesystem is mounted inside {}; unmount it first",
            dir.display()
        ));
    }
    println!("In {}:", dir.display());
    for n in items.iter().take(20) {
        println!("  {}", rh_core::printable(&n.to_string_lossy()));
    }
    if items.len() > 20 {
        println!("  and {} more", items.len() - 20);
    }
    let size = space::size_of(dir).unwrap_or_default().bytes;
    let question = format!(
        "Delete {} for good? That frees {}.",
        counted(items.len()),
        human(size)
    );
    if !agreed(&question)? {
        println!("Nothing was deleted.");
        return Ok(0);
    }
    let failed = empty(dir, &items);
    for (name, e) in &failed {
        eprintln!(
            "error: {}: {e}",
            rh_core::printable(&name.to_string_lossy())
        );
    }
    let gone = items.len() - failed.len();
    println!("Deleted {}.", counted(gone));
    Ok(i32::from(!failed.is_empty()))
}

/// Deletes `items` from the trash at `dir`, each with the note saying where
/// it came from. Only these: something trashed since they were shown stays,
/// and so does the note of one that could not be deleted.
fn empty(dir: &Path, items: &[OsString]) -> Vec<(OsString, std::io::Error)> {
    let mut failed = vec![];
    for name in items {
        let path = dir.join("files").join(name);
        // Neither call follows a link.
        let done = std::fs::symlink_metadata(&path).and_then(|m| {
            if m.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            }
        });
        match done {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => failed.push((name.clone(), e)),
            _ => {
                let mut note = name.clone();
                note.push(".trashinfo");
                let _ = std::fs::remove_file(dir.join("info").join(note));
            }
        }
    }
    failed
}

fn orphans() -> Result<i32> {
    let out = Command::new("pacman")
        .args(["-Qdtq"])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => anyhow!("pacman is not installed"),
            _ => anyhow!("pacman did not run: {e}"),
        })?;
    let list: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| rh_core::printable(l.trim()))
        .filter(|l| !l.is_empty())
        .collect();
    if list.is_empty() {
        if out.status.code() == Some(1) && out.stderr.is_empty() || out.status.success() {
            println!("No orphan packages found.");
            return Ok(0);
        }
        return Err(anyhow!(
            "pacman failed: {}",
            rh_core::printable(String::from_utf8_lossy(&out.stderr).trim())
        ));
    }
    println!("Orphan packages ({}):", list.len());
    for pkg in &list {
        println!("  {pkg}");
    }
    if !agreed(&format!("Remove {} orphan package(s)?", list.len()))? {
        println!("Nothing was removed.");
        return Ok(0);
    }
    // SAFETY: geteuid cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    let mut c = Command::new(if root { "pacman" } else { "sudo" });
    if !root {
        c.arg("pacman");
    }
    let status = c.arg("-Rns").args(&list).status()?;
    Ok(status.code().unwrap_or(1))
}

fn packages() -> Result<i32> {
    let out = Command::new("paccache")
        .args(["-d", KEEP, "--nocolor", "-v"])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                anyhow!("paccache is not installed (it is in pacman-contrib)")
            }
            _ => anyhow!("paccache did not run: {e}"),
        })?;
    let said = String::from_utf8_lossy(&out.stdout);
    // Every version that would go, without a line for its signature too.
    for l in said
        .lines()
        .filter(|l| !l.is_empty() && !l.ends_with(".sig"))
    {
        let indent = if l.starts_with("==>") { "" } else { "  " };
        println!("{indent}{}", rh_core::printable(l));
    }
    if !out.status.success() {
        return Err(anyhow!(
            "paccache failed: {}",
            rh_core::printable(String::from_utf8_lossy(&out.stderr).trim())
        ));
    }
    if said.contains("no candidate packages") {
        return Ok(0);
    }
    println!("The two newest versions of each package stay.");
    if !agreed("Delete the older ones?")? {
        println!("Nothing was deleted.");
        return Ok(0);
    }
    // SAFETY: geteuid cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    let mut c = Command::new(if root { "paccache" } else { "sudo" });
    if !root {
        c.arg("paccache");
    }
    let status = c.args(["-r", KEEP]).status()?;
    Ok(status.code().unwrap_or(1))
}

fn agent_storage() -> Result<i32> {
    let out = Command::new("yard")
        .args(["agent-storage", "--no-save"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => anyhow!("yard is not installed"),
            _ => anyhow!("yard agent-storage did not run: {e}"),
        })?;
    let said = String::from_utf8_lossy(&out.stdout);
    if !said.is_empty() {
        print!("{said}");
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!(
            "yard agent-storage failed: {}",
            rh_core::printable(err.trim())
        ));
    }
    if !agreed("Apply safe-only agent storage cleanup (remove clean merged worktrees and zstd-compress cold JSONL)?")? {
        println!("Nothing was changed.");
        return Ok(0);
    }
    let status = Command::new("yard")
        .args(["agent-storage", "--apply", "--safe-only"])
        .status()?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It deletes for good, so: the link and not what it points at, only
    /// what was shown, and nothing outside the trash.
    #[test]
    fn emptying_the_trash_takes_only_what_was_shown() {
        let root = std::env::temp_dir().join(format!("rh-trash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let trash = root.join("Trash");
        for d in ["Trash/files/dir/deep", "Trash/info", "keep"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in [
            "keep/precious",
            "Trash/files/dir/deep/x",
            "Trash/files/note",
            "Trash/info/note.trashinfo",
            "Trash/info/dir.trashinfo",
        ] {
            std::fs::write(root.join(f), "x").unwrap();
        }
        std::os::unix::fs::symlink(root.join("keep"), trash.join("files/link")).unwrap();
        let shown = names(&trash.join("files")).unwrap();
        assert_eq!(shown.len(), 3);
        std::fs::write(trash.join("files/later"), "x").unwrap();
        std::fs::write(trash.join("info/later.trashinfo"), "x").unwrap();

        assert!(empty(&trash, &shown).is_empty());
        assert_eq!(names(&trash.join("files")).unwrap(), ["later"]);
        assert_eq!(names(&trash.join("info")).unwrap(), ["later.trashinfo"]);
        assert!(root.join("keep/precious").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
