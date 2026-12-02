//! Calculate the actual managed install profile. Unknown configuration and
//! scripts stay on the destination-only path. Credentials are never serialized.
use super::{tree, ADAPTER, INSTALL};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::{CString, OsStr, OsString},
    fs,
    io::Write,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(super) struct Inputs {
    pub bun: PathBuf,
    pub files: BTreeMap<PathBuf, Vec<u8>>,
    pub modules: Vec<PathBuf>,
    pub kits: Vec<PathBuf>,
    pub direct_packages: BTreeMap<PathBuf, BTreeMap<String, bool>>,
    pub scripts: Vec<(String, String)>,
    pub key: String,
    pub readiness_key: String,
    pub unknown_script_inputs: bool,
    pub authorization: String,
    pub lock_digest: String,
    pub reusable: bool,
    pub private_reason: Option<&'static str>,
}

impl Inputs {
    pub fn install(&self, cwd: &Path) -> Command {
        let mut command = Command::new(&self.bun);
        command.current_dir(cwd).args(INSTALL);
        // The validated profile has fixed resolver/linker/script behavior. Keep
        // the user's actual package configuration on the private install path.
        if self.reusable {
            command.env_clear().envs(base_env());
        }
        command
    }
}

fn base_env() -> Vec<(OsString, OsString)> {
    [
        "HOME",
        "PATH",
        "XDG_CONFIG_HOME",
        "BUN_INSTALL_CACHE_DIR",
        "TMPDIR",
        "https_proxy",
        "http_proxy",
        "no_proxy",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
    ]
    .iter()
    .filter_map(|&k| Some((k.into(), env::var_os(k)?)))
    .collect()
}

fn files(project: &Path, args: &[&str]) -> Result<Vec<PathBuf>> {
    let out = crate::git_runner::command(project)?.args(args).output()?;
    ensure!(out.status.success(), "could not enumerate Git inputs");
    Ok(out
        .stdout
        .split(|&c| c == 0)
        .filter(|line| !line.is_empty())
        .map(|line| PathBuf::from(OsStr::from_bytes(line)))
        .collect())
}

pub(super) fn exe(name: &str) -> Result<PathBuf> {
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|p| {
            p.is_absolute() && Some(p.as_os_str()) != env::var_os("COWTREE_BUN_BIN").as_deref()
        })
        .map(|p| p.join(name))
        .filter(|p| {
            if !p.is_file() {
                return false;
            }
            let Ok(name) = CString::new(p.as_os_str().as_bytes()) else {
                return false;
            };
            // SAFETY: the path is NUL-terminated and valid through this call.
            unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
        })
        .find_map(|p| p.canonicalize().ok())
        .with_context(|| format!("cannot locate {name} on an absolute PATH entry"))
}

fn safe_read(root: &Path, rel: &Path) -> Result<Vec<u8>> {
    tree::real_parents(root, rel)?;
    let path = root.join(rel);
    ensure!(
        path.symlink_metadata()?.is_file(),
        "regular file required at {}",
        path.display()
    );
    Ok(fs::read(path)?)
}

fn hash(bytes: &[u8]) -> String {
    crate::journal::hex(&Sha256::digest(bytes))
}

// Query the installed runtime outside the project. The lock itself is data:
// parse its existing bytes without making a path or module specifier from them.
fn runtime(bun: &Path, text_lock: Option<&[u8]>) -> Result<Value> {
    const PROBE: &str = r#"console.log(JSON.stringify({versions:process.versions,
        arch:process.arch, os:process.platform, umask:process.umask(),
        libc:process.report.getReport().header.glibcVersionRuntime ?? "musl/unknown"}))"#;
    let out = Command::new(bun)
        .env_clear()
        .envs(base_env())
        .current_dir("/")
        .args(["--no-env-file", "--config=/dev/null", "-e", PROBE])
        .output()?;
    ensure!(
        out.status.success(),
        "cannot query Bun runtime {}",
        bun.display()
    );
    let mut info: Value = serde_json::from_slice(&out.stdout)?;
    if let Some(bytes) = text_lock {
        let lock: Value =
            serde_json_lenient::from_slice(bytes).context("parse bun.lock as JSONC")?;
        let workspaces = lock["workspaces"]
            .as_object()
            .context("invalid bun.lock workspace map")?;
        info["workspaces"] = serde_json::json!(workspaces.keys().collect::<Vec<_>>());
        let packages = lock["packages"]
            .as_object()
            .context("invalid bun.lock package map")?;
        let mut kits = Vec::new();
        let mut external = false;
        let mut unsealed = false;
        for value in packages.values() {
            let row = value
                .as_array()
                .context("invalid bun.lock package record")?;
            let resolution = row
                .first()
                .and_then(Value::as_str)
                .context("missing bun.lock resolution")?;
            let integrity = row.iter().filter_map(Value::as_str).find(|s| {
                ["sha256-", "sha384-", "sha512-"]
                    .iter()
                    .any(|prefix| s.starts_with(prefix))
            });
            if resolution.starts_with("@sveltejs/kit@") {
                kits.push((resolution, integrity));
            }
            external |= ["@file:", "@link:", "@folder:", "@../", "@./", "@/"]
                .iter()
                .any(|pattern| resolution.contains(pattern));
            unsealed |= !resolution.contains("@workspace:") && integrity.is_none();
        }
        info["kit"] = serde_json::json!(kits);
        info["external"] = external.into();
        info["unsealed"] = unsealed.into();
    }
    Ok(info)
}

fn lifecycle(name: &str) -> bool {
    matches!(
        name,
        "preinstall" | "install" | "postinstall" | "preprepare" | "prepare" | "postprepare"
    )
}

fn has_config(path: &Path) -> Result<bool> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes.split(|c| *c == b'\n').any(|line| {
            let s = String::from_utf8_lossy(line);
            let s = s.trim();
            !s.is_empty() && !s.starts_with('#') && !s.starts_with(';')
        })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// Git's pathspec glob does not implement Bun's brace alternatives. Match such
// declarations with the installed Bun on data from Git, outside the checkout.
// The probe neither traverses paths from patterns nor loads project code.
fn check_bun_globs(
    project: &Path,
    bun: &Path,
    patterns: &[&str],
    locked: &std::collections::BTreeSet<PathBuf>,
) -> Result<()> {
    let mut candidates = Vec::new();
    for manifest in files(
        project,
        &[
            "ls-files",
            "-co",
            "--exclude=node_modules/",
            "-z",
            "--",
            ":(glob)**/package.json",
        ],
    )? {
        let dir = manifest.parent().unwrap();
        if !locked.contains(dir) && project.join(&manifest).is_file() {
            // Bun's glob API takes JS strings. The conversion is only used
            // for matching; all filesystem access uses the original path.
            candidates.push(dir.to_string_lossy().into_owned());
        }
    }
    if candidates.is_empty() {
        return Ok(());
    }
    const CHECK: &str = r#"const [patterns, dirs] = JSON.parse(await Bun.stdin.text());
        const include = [], exclude = [];
        for (const p of patterns) {
            const negative = p.startsWith("!");
            const glob = new Bun.Glob((negative ? p.slice(1) : p).replace(/^(?:\.\/)+|\/+$/g, ""));
            (negative ? exclude : include).push(glob);
        }
        console.log(JSON.stringify(dirs.find(d => include.some(g => g.match(d)) && !exclude.some(g => g.match(d))) ?? null));"#;
    let mut child = Command::new(bun)
        .env_clear()
        .envs(base_env())
        .current_dir("/")
        .args(["--no-env-file", "--config=/dev/null", "-e", CHECK])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("missing Bun probe input")?;
    let data = serde_json::to_vec(&(patterns, candidates))?;
    let written = stdin.write_all(&data);
    drop(stdin);
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "could not match declared Bun workspaces"
    );
    written?;
    let extra: Option<String> = serde_json::from_slice(&out.stdout)?;
    if let Some(dir) = extra {
        bail!("workspace {dir}/package.json is missing from the frozen lockfile");
    }
    Ok(())
}

pub(super) fn load(common: &Path, project: &Path) -> Result<Inputs> {
    load_with_local_configs(common, project, &BTreeMap::new())
}

// Prior to copying any local file, authorize the effective checkout as it
// will look after publication. Only explicitly granted resolver configs may
// fill missing inputs. The post-copy pass reads the actual workspace again.
pub(super) fn load_with_local_configs(
    common: &Path,
    project: &Path,
    pending: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<Inputs> {
    let project = project.canonicalize()?;
    let repo: Value = serde_json::from_slice(&fs::read(common.join("cowtree/repo.json"))?)?;
    let id = repo["repo_id"]
        .as_str()
        .context("missing repository identity")?;
    let bun = exe("bun")?;
    let lock = if project.join("bun.lock").try_exists()? {
        "bun.lock"
    } else {
        "bun.lockb"
    };
    let lock_bytes = safe_read(&project, Path::new(lock))
        .context("a frozen bun.lock or bun.lockb is required")?;
    let lock_digest = hash(&lock_bytes);
    let info = runtime(&bun, (lock == "bun.lock").then_some(lock_bytes.as_slice()))?;
    ensure!(
        info["external"] != true,
        "file/link dependencies require a locally verified adapter"
    );
    let mut reason = None;
    let mut unknown_script_inputs = false;
    if lock == "bun.lockb" || info["unsealed"] == true {
        reason = Some("binary lock or dependency with unverified integrity");
    }
    let mut key = Sha256::new();
    let mut grant = Sha256::new();
    for val in [id, ADAPTER] {
        tree::field(&mut key, val.as_bytes());
        tree::field(&mut grant, val.as_bytes());
    }
    tree::field(&mut key, serde_json::to_string(&info)?.as_bytes());
    tree::field(
        &mut key,
        b"frozen,copyfile,lockfile-default-linker,ignore-scripts",
    );
    if let Ok(node) = exe("node") {
        let out = Command::new(&node)
            .env_clear()
            .current_dir("/")
            .args([
                "-p",
                "JSON.stringify([process.version,process.versions.modules,process.versions.napi])",
            ])
            .output()?;
        ensure!(out.status.success(), "cannot query Node runtime");
        tree::field(&mut key, &out.stdout);
    }

    let tracked = files(
        &project,
        &[
            "ls-files",
            "-z",
            "--",
            ":(glob)**/node_modules",
            ":(glob)**/node_modules/**",
            ":(glob)**/.svelte-kit",
            ":(glob)**/.svelte-kit/**",
        ],
    )?;
    ensure!(
        tracked.is_empty(),
        "tracked dependencies or generated output overlap the managed environment"
    );

    let mut inputs = BTreeMap::new();
    inputs.insert(PathBuf::from(lock), lock_bytes);
    let mut modules = Vec::new();
    let mut kits = Vec::new();
    let mut direct_packages = BTreeMap::new();
    let mut scripts = Vec::new();
    let mut workspaces = std::collections::BTreeSet::from([PathBuf::new()]);
    if let Some(names) = info["workspaces"].as_array() {
        for name in names {
            let path = PathBuf::from(name.as_str().context("invalid workspace name")?);
            if !path.as_os_str().is_empty() {
                tree::relative(&path)?;
            }
            workspaces.insert(path);
        }
    }
    let root = safe_read(&project, Path::new("package.json"))?;
    let root_manifest: Value = serde_json_lenient::from_slice(&root)?;
    if let Some(declared) = root_manifest.get("workspaces") {
        ensure!(
            lock != "bun.lockb",
            "workspace layout requires a text bun.lock"
        );
        let patterns = declared
            .as_array()
            .or_else(|| declared["packages"].as_array())
            .context("invalid workspace definition")?;
        let patterns = patterns
            .iter()
            .map(|value| value.as_str().context("invalid workspace pattern"))
            .collect::<Result<Vec<_>>>()?;
        let uses_braces = patterns.iter().any(|pattern| pattern.contains(['{', '}']));
        if uses_braces {
            check_bun_globs(&project, &bun, &patterns, &workspaces)?;
        }
        let mut args = vec![];
        for pattern in patterns.into_iter().filter(|_| !uses_braces) {
            let (magic, pattern) = pattern
                .strip_prefix('!')
                .map_or(("glob", pattern), |p| ("exclude,glob", p));
            let pattern = pattern.trim_start_matches("./").trim_end_matches('/');
            if pattern.is_empty() {
                continue;
            }
            args.push(format!(":({magic}){pattern}/package.json"));
        }
        if !args.is_empty() {
            let mut cmd = crate::git_runner::command(&project)?;
            let out = cmd
                .args(["ls-files", "-co", "--exclude=node_modules/", "-z", "--"])
                .args(&args)
                .output()?;
            ensure!(
                out.status.success(),
                "could not enumerate declared Bun workspaces"
            );
            for bytes in out.stdout.split(|&c| c == 0).filter(|p| !p.is_empty()) {
                let rel = Path::new(OsStr::from_bytes(bytes));
                if project.join(rel).is_file() {
                    ensure!(
                        workspaces.contains(rel.parent().unwrap()),
                        "workspace {} is missing from the frozen lockfile",
                        rel.display()
                    );
                }
            }
        }
    }
    for dir in &workspaces {
        let rel = dir.join("package.json");
        let bytes = safe_read(&project, &rel)?;
        let m: Value = serde_json_lenient::from_slice(&bytes)
            .with_context(|| format!("parse {}", rel.display()))?;
        inputs.insert(rel.clone(), bytes);
        modules.push(dir.join("node_modules"));
        let kit = ["devDependencies", "dependencies"]
            .into_iter()
            .any(|s| m[s].get("@sveltejs/kit").is_some());
        if kit {
            tree::field(&mut grant, b"run svelte-kit sync");
            tree::field(&mut grant, dir.as_os_str().as_bytes());
            tree::field(&mut grant, info["kit"].to_string().as_bytes());
            if lock == "bun.lockb" {
                tree::field(&mut grant, lock_digest.as_bytes());
            }
            kits.push(dir.clone());
        }
        for group in ["dependencies", "devDependencies", "optionalDependencies"] {
            if let Some(deps) = m[group].as_object() {
                for (name, version) in deps {
                    // Dependency names form node_modules paths (possibly scoped).
                    let components: Vec<_> = name.split('/').collect();
                    ensure!(
                        matches!(components.as_slice(), [one] if !one.starts_with('@'))
                            || matches!(components.as_slice(), [scope, _] if scope.starts_with('@')),
                        "invalid dependency name in {}",
                        rel.display()
                    );
                    tree::relative(Path::new(name))?;
                    ensure!(
                        components
                            .iter()
                            .all(|part| !part.is_empty() && *part != "." && *part != ".."),
                        "invalid dependency name in {}",
                        rel.display()
                    );
                    direct_packages
                        .entry(dir.clone())
                        .or_insert_with(BTreeMap::new)
                        .insert(name.clone(), m["optionalDependencies"].get(name).is_none());
                    let version = version.as_str().context("invalid dependency version")?;
                    ensure!(
                        !["file:", "link:", "../", "./", "/", "~/"]
                            .iter()
                            .any(|p| version.starts_with(p)),
                        "file/link dependency in {}; use a declared Bun workspace dependency",
                        rel.display()
                    );
                }
            }
        }
        if let Some(bin) = m.get("bin") {
            let entries = match bin {
                Value::String(path) => vec![path.as_str()],
                Value::Object(map) => map
                    .values()
                    .map(|v| v.as_str().context("invalid package bin path"))
                    .collect::<Result<Vec<_>>>()?,
                _ => bail!("invalid package bin in {}", rel.display()),
            };
            for executable in entries {
                let path = dir.join(executable.strip_prefix("./").unwrap_or(executable));
                let bytes = safe_read(&project, &path)?;
                if project.join(&path).metadata()?.mode() & 0o111 == 0 {
                    reason = Some("workspace bin requires executable mode preparation");
                }
                if m["name"] == "@sveltejs/kit" {
                    tree::field(&mut grant, &bytes);
                }
                inputs.insert(path, bytes);
            }
        }
        for name in [
            "trustedDependencies",
            "patchedDependencies",
            "overrides",
            "resolutions",
        ] {
            if let Some(value) = m.get(name) {
                tree::field(&mut grant, rel.as_os_str().as_bytes());
                tree::field(&mut grant, name.as_bytes());
                tree::field(&mut grant, value.to_string().as_bytes());
                if name == "patchedDependencies"
                    || (name == "trustedDependencies"
                        && value.as_array().is_none_or(|a| !a.is_empty()))
                {
                    reason = Some("package patches or trusted dependency scripts");
                }
            }
        }
        if let Some(patches) = m.get("patchedDependencies") {
            for patch in patches
                .as_object()
                .context("invalid patchedDependencies")?
                .values()
            {
                let path = Path::new(patch.as_str().context("invalid patchedDependencies file")?);
                let bytes = safe_read(&project, path)?;
                inputs.insert(path.to_owned(), bytes);
            }
        }
        if let Some(map) = m["scripts"].as_object() {
            for (name, script) in map.iter().filter(|(s, _)| lifecycle(s)) {
                let script = script
                    .as_str()
                    .context("invalid package lifecycle script")?;
                scripts.push((format!("{} {name}", rel.display()), script.to_owned()));
                tree::field(&mut grant, rel.as_os_str().as_bytes());
                tree::field(&mut grant, name.as_bytes());
                tree::field(&mut grant, script.as_bytes());
                if !(kit
                    && name == "prepare"
                    && matches!(
                        script.trim(),
                        "svelte-kit sync" | "svelte-kit sync || echo ''"
                    ))
                {
                    reason = Some("project lifecycle scripts");
                    unknown_script_inputs = true;
                }
            }
        }
        for cfg in [
            "svelte.config.js",
            "svelte.config.ts",
            "svelte.config.mjs",
            "svelte.config.cjs",
            "vite.config.js",
            "vite.config.ts",
            "vite.config.mjs",
            "vite.config.mts",
        ] {
            let r = dir.join(cfg);
            if kit && project.join(&r).try_exists()? {
                let bytes = safe_read(&project, &r)?;
                tree::field(&mut grant, r.as_os_str().as_bytes());
                tree::field(&mut grant, &bytes);
                tree::field(&mut key, r.as_os_str().as_bytes());
                tree::field(&mut key, &bytes);
            }
        }
    }
    ensure!(
        modules.len() == workspaces.len(),
        "a locked workspace is missing its package.json"
    );
    for (rel, bytes) in &inputs {
        tree::field(&mut key, rel.as_os_str().as_bytes());
        tree::field(&mut key, bytes);
    }
    let mut configs = vec![
        PathBuf::from("/etc/npmrc"),
        PathBuf::from("/etc/bunfig.toml"),
    ];
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        configs.extend([
            home.join(".npmrc"),
            home.join(".bunfig.toml"),
            home.join(".config/.bunfig.toml"),
        ]);
    }
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
        configs.push(PathBuf::from(xdg).join(".bunfig.toml"));
    }
    for name in [
        "npm_config_userconfig",
        "NPM_CONFIG_USERCONFIG",
        "NPM_CONFIG_GLOBALCONFIG",
        "npm_config_globalconfig",
    ] {
        if let Some(path) = env::var_os(name) {
            configs.push(PathBuf::from(path));
        }
    }
    for name in [
        "bunfig.toml",
        ".npmrc",
        "pnpm-workspace.yaml",
        ".env",
        ".env.local",
        ".env.development",
        ".env.production",
        ".env.test",
    ] {
        let rel = Path::new(name);
        if project.join(rel).try_exists()? {
            let bytes = safe_read(&project, rel)?;
            // A change to project resolver configuration can expand executable scope.
            // Scope binding is private, repo-specific, and never logs configuration.
            if !name.starts_with(".env") {
                tree::field(&mut grant, name.as_bytes());
                tree::field(&mut grant, &bytes);
            }
            configs.push(project.join(rel));
        } else if let Some(bytes) = pending.get(rel) {
            tree::field(&mut grant, name.as_bytes());
            tree::field(&mut grant, bytes);
        }
    }
    for path in configs {
        if has_config(&path)? {
            reason = Some("custom package-manager or environment configuration");
            let meta = path.metadata()?;
            if path.starts_with(&project) {
                // A private digest distinguishes effective checkout-local configuration.
                tree::field(
                    &mut key,
                    path.strip_prefix(&project)?.as_os_str().as_bytes(),
                );
                tree::field(&mut key, &meta.ctime().to_le_bytes());
                tree::field(&mut key, &meta.ctime_nsec().to_le_bytes());
            } else {
                // Track edits to private user settings without reading credentials into the key.
                tree::field(&mut key, path.as_os_str().as_bytes());
                tree::field(&mut key, &meta.ctime().to_le_bytes());
                tree::field(&mut key, &meta.ctime_nsec().to_le_bytes());
            }
        }
    }
    for (k, v) in env::vars_os().collect::<BTreeMap<_, _>>() {
        let name = k.to_string_lossy().to_ascii_lowercase();
        if name.starts_with("npm_config_")
            || name.starts_with("bun_install_")
            || matches!(
                name.as_str(),
                "node_env" | "bun_options" | "bunfig" | "bun_env" | "node_auth_token" | "npm_token"
            )
        {
            if matches!(
                name.as_str(),
                "npm_config_user_agent" | "npm_config_node_gyp" | "bun_install_cache_dir"
            ) {
                continue;
            }
            reason = Some("custom package-manager environment");
            tree::field(&mut key, name.as_bytes());
            if !["token", "auth", "password", "secret", "key"]
                .iter()
                .any(|p| name.contains(p))
            {
                tree::field(&mut key, v.as_os_str().as_bytes());
            }
        }
    }
    let key = crate::journal::hex(&key.finalize());
    let mut ready = Sha256::new();
    tree::field(&mut ready, key.as_bytes());
    if !kits.is_empty() {
        // Kit emits declarations for environment names (including private
        // names and configurable prefixes). Values never enter this key.
        let names: std::collections::BTreeSet<_> = env::vars_os().map(|(name, _)| name).collect();
        for name in names {
            tree::field(&mut ready, name.as_os_str().as_bytes());
        }
        // Sync uses Vite development mode. kit.env.dir may select a nested
        // directory, including locally ignored files. Observe metadata only.
        for rel in files(
            &project,
            &[
                "ls-files",
                "-co",
                "--exclude=node_modules/",
                "-z",
                "--",
                ":(glob)**/.env",
                ":(glob)**/.env.local",
                ":(glob)**/.env.development",
                ":(glob)**/.env.development.local",
            ],
        )? {
            match project.join(&rel).symlink_metadata() {
                Ok(meta) if meta.is_file() => {
                    tree::field(&mut ready, rel.as_os_str().as_bytes());
                    tree::field(&mut ready, &meta.ctime().to_le_bytes());
                    tree::field(&mut ready, &meta.ctime_nsec().to_le_bytes());
                }
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        // SvelteKit's generated types depend on the checked-out route layout.
        // Keep checkout identity out of the reusable dependency snapshot key.
        let head = crate::git_runner::command(&project)?
            .args(["rev-parse", "--verify", "HEAD"])
            .output()?;
        ensure!(head.status.success(), "cannot resolve SvelteKit checkout");
        tree::field(&mut ready, &head.stdout);
        // Route entry files use Kit's +name convention in *any* configured
        // routes directory. This also covers custom page extensions without
        // evaluating the project's JS configuration during a status query.
        let mut paths = vec![":(glob)**/+*".to_owned()];
        // The matcher directory and module extensions are configurable. A
        // route segment [name=matcher] names the source to observe without
        // executing configuration on a status query.
        let routes = files(
            &project,
            &[
                "ls-files",
                "-co",
                "--exclude-standard",
                "--exclude=node_modules/",
                "--exclude=.svelte-kit/",
                "-z",
                "--",
                ":(glob)**/+*",
            ],
        )?;
        let mut matchers = std::collections::BTreeSet::new();
        for route in &routes {
            for part in route.components() {
                let Some(name) = part.as_os_str().to_str() else {
                    continue;
                };
                for segment in name.split('[').skip(1) {
                    let Some((_, matcher)) = segment
                        .split(']')
                        .next()
                        .and_then(|param| param.split_once('='))
                    else {
                        continue;
                    };
                    if !matcher.is_empty()
                        && matcher
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        matchers.insert(format!(":(glob)**/{matcher}.*"));
                    }
                }
            }
        }
        paths.extend(matchers);
        for kit in &kits {
            for dir in ["src/routes", "src/params"] {
                paths.push(format!(":(glob){}/**", kit.join(dir).display()));
            }
        }
        let diff = crate::git_runner::command(&project)?
            .args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--binary",
                "HEAD",
                "--",
            ])
            .args(&paths)
            .output()?;
        ensure!(
            diff.status.success(),
            "cannot inspect SvelteKit checkout inputs"
        );
        tree::field(&mut ready, &diff.stdout);
        let mut args = vec![
            "ls-files",
            "--others",
            "--exclude-standard",
            "--exclude=node_modules/",
            "--exclude=.svelte-kit/",
            "-z",
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        for rel in files(&project, &args)? {
            tree::field(&mut ready, rel.as_os_str().as_bytes());
            tree::field(&mut ready, &safe_read(&project, &rel)?);
        }
    }
    Ok(Inputs {
        bun,
        files: inputs,
        modules,
        kits,
        direct_packages,
        scripts,
        key,
        readiness_key: crate::journal::hex(&ready.finalize()),
        unknown_script_inputs,
        authorization: crate::journal::hex(&grant.finalize()),
        lock_digest,
        reusable: reason.is_none(),
        private_reason: reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::Temporary;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn runtime_stub(temp: &Temporary) -> Result<PathBuf> {
        let path = temp.0.join("bun");
        fs::write(&path, "#!/bin/sh\nprintf '%s\\n' '{\"arch\":\"test\"}'\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }

    #[test]
    fn bun_lock_distinguishes_workspace_external_and_unpinned_resolutions() -> Result<()> {
        let temp = Temporary::create(&env::temp_dir())?;
        let bun = runtime_stub(&temp)?;
        for (resolution, integrity, external, unsealed) in [
            ("pkg@workspace:packages/p", None, false, false),
            ("pkg@file:../pkg", None, true, true),
            ("pkg@link:/outside", None, true, true),
            ("pkg@1.2.3", Some("sha512-fixture"), false, false),
            ("pkg@1.2.3", None, false, true),
        ] {
            let mut row = vec![resolution];
            row.extend(integrity);
            let lock = serde_json::to_vec(&serde_json::json!({
                "workspaces": {"": {}, "packages/p": {}}, "packages": {"pkg": row}
            }))?;
            let info = runtime(&bun, Some(&lock))?;
            assert_eq!(info["workspaces"], serde_json::json!(["", "packages/p"]));
            assert_eq!(info["external"], external, "{resolution:?}");
            assert_eq!(info["unsealed"], unsealed, "{resolution:?}");
        }
        Ok(())
    }

    #[test]
    fn invalid_bun_lock_shapes_fail_with_a_known_runtime() -> Result<()> {
        let temp = Temporary::create(&env::temp_dir())?;
        let bun = runtime_stub(&temp)?;
        for lock in [
            "{",
            "{}",
            r#"{"workspaces":[],"packages":{}}"#,
            r#"{"workspaces":{},"packages":null}"#,
            r#"{"workspaces":{},"packages":{"pkg":{}}}"#,
            r#"{"workspaces":{},"packages":{"pkg":[]}}"#,
            r#"{"workspaces":{},"packages":{"pkg":[false]}}"#,
        ] {
            assert!(runtime(&bun, Some(lock.as_bytes())).is_err(), "{lock}");
        }
        Ok(())
    }

    #[test]
    fn safe_read_rejects_metadata_parent_traversal_and_symlink_inputs() -> Result<()> {
        let temp = Temporary::create(&env::temp_dir())?;
        let project = temp.0.join("project");
        let private = temp.0.join("private");
        fs::create_dir(&project)?;
        fs::create_dir(&private)?;
        fs::write(private.join("package.json"), b"outside")?;
        fs::write(project.join("package.json"), b"inside")?;
        symlink(&private, project.join("dir-link"))?;
        symlink(private.join("package.json"), project.join("file-link"))?;
        fs::create_dir(project.join(".git"))?;
        fs::write(project.join(".git/config"), b"metadata")?;
        assert_eq!(safe_read(&project, Path::new("package.json"))?, b"inside");
        for rel in [
            "dir-link/package.json",
            "file-link",
            ".git/config",
            "../private/package.json",
            "",
            "/",
        ] {
            assert!(safe_read(&project, Path::new(rel)).is_err(), "{rel:?}");
        }
        Ok(())
    }
}
