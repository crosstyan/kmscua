//! Locate internal kmscua helper executables (`cua-planner`, `cua-skydive`,
//! `kmscua-overlay`, etc.) across development builds and system installs.

use std::path::{Path, PathBuf};

use anyhow::{ensure, Result};

const SYSTEM_DIRS: &[&str] = &["/usr/local/libexec/kmscua", "/usr/libexec/kmscua"];

/// Resolve an internal helper executable by name.
///
/// Search order:
/// 1. `KMSCUA_LIBEXEC_DIR/<name>` (when `KMSCUA_LIBEXEC_DIR` is set and non-empty)
/// 2. Sibling of `std::env::current_exe()?`
/// 3. `/usr/local/libexec/kmscua/<name>`
/// 4. `/usr/libexec/kmscua/<name>`
/// 5. Fallback to the sibling path so spawn errors report a clear expected path.
pub fn resolve_helper(name: &str) -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let env_dir = std::env::var_os("KMSCUA_LIBEXEC_DIR").filter(|v| !v.is_empty());
    resolve_with(name, env_dir.as_deref().map(Path::new), &exe, SYSTEM_DIRS)
}

fn resolve_with(
    name: &str,
    env_dir: Option<&Path>,
    current_exe: &Path,
    system_dirs: &[&str],
) -> Result<PathBuf> {
    ensure!(
        !name.is_empty() && !name.contains('/') && !name.contains('\\') && name != "." && name != "..",
        "invalid helper name {name:?}"
    );
    if let Some(dir) = env_dir {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let sibling = current_exe.with_file_name(name);
    if sibling.is_file() {
        return Ok(sibling);
    }
    for dir in system_dirs {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Ok(sibling)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kmscua-libexec-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn search_order_env_then_sibling_then_system_then_fallback() {
        let root = tmpdir("order");
        let env_dir = root.join("env");
        let bin_dir = root.join("bin");
        let sys1 = root.join("sys1");
        let sys2 = root.join("sys2");
        for d in [&env_dir, &bin_dir, &sys1, &sys2] {
            fs::create_dir_all(d).unwrap();
        }
        let exe = bin_dir.join("cua");
        let sys = [sys1.to_str().unwrap(), sys2.to_str().unwrap()];

        // 5. Fallback to sibling when nothing exists.
        assert_eq!(
            resolve_with("cua-planner", Some(&env_dir), &exe, &sys).unwrap(),
            bin_dir.join("cua-planner")
        );

        // 4. Second system dir.
        fs::write(sys2.join("cua-planner"), b"").unwrap();
        assert_eq!(
            resolve_with("cua-planner", Some(&env_dir), &exe, &sys).unwrap(),
            sys2.join("cua-planner")
        );

        // 3. First system dir overrides second.
        fs::write(sys1.join("cua-planner"), b"").unwrap();
        assert_eq!(
            resolve_with("cua-planner", Some(&env_dir), &exe, &sys).unwrap(),
            sys1.join("cua-planner")
        );

        // 2. Sibling overrides system dirs.
        fs::write(bin_dir.join("cua-planner"), b"").unwrap();
        assert_eq!(
            resolve_with("cua-planner", Some(&env_dir), &exe, &sys).unwrap(),
            bin_dir.join("cua-planner")
        );

        // 1. KMSCUA_LIBEXEC_DIR overrides sibling.
        fs::write(env_dir.join("cua-planner"), b"").unwrap();
        assert_eq!(
            resolve_with("cua-planner", Some(&env_dir), &exe, &sys).unwrap(),
            env_dir.join("cua-planner")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_invalid_helper_names() {
        let exe = Path::new("/usr/local/bin/cua");
        for bad in ["", "../cua-planner", "a/b", ".."] {
            assert!(resolve_with(bad, None, exe, &[]).is_err(), "{bad:?}");
        }
    }
}
