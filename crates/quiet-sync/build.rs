use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

const INPUTS: &[&str] = &[
    "index.html",
    "vite.config.ts",
    "tsconfig.json",
    "public",
    "src",
];
const MANIFESTS: &[&str] = &["package.json", "package-lock.json"];

fn npm(dir: &Path, args: &[&str]) -> io::Result<()> {
    let exe = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let status = Command::new(exe)
        .current_dir(dir)
        .args(args)
        .status()
        .map_err(|e| io::Error::other(format!("cannot run npm to build the web app: {e}")))?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "npm {} failed: {status}",
            args.join(" ")
        )));
    }
    Ok(())
}

fn copy(source: &Path, target: &Path) -> io::Result<()> {
    if source.is_dir() {
        fs::create_dir_all(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy(&entry.path(), &target.join(entry.file_name()))?;
        }
    } else {
        fs::copy(source, target)?;
    }
    Ok(())
}

fn installed(dir: &Path, web: &Path) -> bool {
    if !dir.join("node_modules/vite/package.json").is_file() {
        return false;
    }
    let Ok(stamp) =
        fs::metadata(dir.join("node_modules/.package-lock.json")).and_then(|m| m.modified())
    else {
        return false;
    };
    MANIFESTS.iter().all(|name| {
        fs::metadata(web.join(name))
            .and_then(|m| m.modified())
            .is_ok_and(|m| m <= stamp)
    })
}

fn main() -> io::Result<()> {
    let web = Path::new("../../web");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for input in INPUTS.iter().chain(MANIFESTS) {
        println!("cargo::rerun-if-changed={}", web.join(input).display());
    }

    // Reuse a current local installation. On a clean checkout npm ci must never remove a developer's dependencies.
    let work = out.join("web");
    let project = if installed(web, web) {
        web
    } else {
        fs::create_dir_all(&work)?;
        if !installed(&work, web) {
            for name in MANIFESTS {
                copy(&web.join(name), &work.join(name))?;
            }
            npm(
                &work,
                &[
                    "ci",
                    "--include=dev",
                    "--prefer-offline",
                    "--ignore-scripts",
                    "--no-audit",
                    "--no-fund",
                ],
            )?;
        }
        for name in INPUTS {
            let target = work.join(name);
            if target.is_dir() {
                fs::remove_dir_all(&target)?;
            }
            copy(&web.join(name), &target)?;
        }
        &work
    };
    let dist = out.join("dist");
    npm(
        project,
        &[
            "run",
            "build",
            "--",
            "--emptyOutDir",
            "--outDir",
            dist.to_str().expect("UTF-8 Cargo output path"),
        ],
    )
}
