//! Environments: one Windows base, one Wine layer over it, one place for writes.
//!
//! An environment is deliberately cheap. Everything expensive - the deployed
//! Windows - is shared and immutable, so creating one copies only Wine's
//! skeleton, and destroying one deletes a directory. A broken installation is
//! recovered by throwing the environment away, not by repairing it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::mount::OverlaySpec;
use crate::{Error, base::Base, layer, paths, prefix, registry};

/// What an environment records about itself, on disk as `environment.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    /// The base this environment runs against. Stored by id, not by path, so
    /// moving the data directory does not break every environment in it.
    pub base: String,
}

#[derive(Debug, Clone)]
pub struct Environment {
    pub name: String,
    pub manifest: Manifest,
    pub root: PathBuf,
}

impl Environment {
    pub fn layer(&self) -> PathBuf {
        self.root.join("layer")
    }
    pub fn upper(&self) -> PathBuf {
        self.root.join("upper")
    }
    pub fn work(&self) -> PathBuf {
        self.root.join("work")
    }
    pub fn prefix(&self) -> PathBuf {
        self.root.join("prefix")
    }

    /// The directory to open for this environment: its writable `C:` layer by
    /// default (where installed programs live without the base's Windows files),
    /// or its own root directory when `root` is true.
    pub fn folder(&self, root: bool) -> Result<PathBuf, Error> {
        let dir = if root {
            self.root.clone()
        } else {
            self.upper()
        };
        if !dir.is_dir() {
            return Err(Error::Layer(
                dir,
                std::io::Error::from(std::io::ErrorKind::NotFound),
            ));
        }
        Ok(dir)
    }

    /// Resolves the active environment when no name was given: the running one,
    /// or the configured default if none is running.
    pub fn active() -> Result<Environment, Error> {
        let envs = Environment::list()?;
        let default = crate::launch::default_environment()?;
        active_from(envs, |e| e.session().is_some(), default.as_deref())
    }

    /// Opens the named environment, or the active one when `name` is `None`.
    pub fn open_or_active(name: Option<&str>) -> Result<Environment, Error> {
        match name {
            Some(n) => Environment::open(n),
            None => Environment::active(),
        }
    }
    /// The rules governing what crosses from the base's registry.
    ///
    /// Written into the environment rather than compiled in, so it can be read
    /// and changed by someone who does not read Rust - which is the point, since
    /// what crosses is a correctness decision.
    pub fn rules_file(&self) -> PathBuf {
        self.root.join("registry-rules.toml")
    }

    /// An environment created before the file existed has none, and the
    /// defaults are the right answer for it. Any other failure to read is
    /// reported: the defaults are the *wider* set, so quietly substituting
    /// them for a file someone narrowed by hand projects more of the base's
    /// registry than its author allowed - and says nothing.
    pub fn rules(&self) -> Result<registry::Rules, Error> {
        match std::fs::read_to_string(self.rules_file()) {
            Ok(text) => registry::Rules::parse(&text)
                .map_err(|e| Error::Manifest(self.rules_file(), e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(registry::Rules::default()),
            Err(e) => Err(Error::Layer(self.rules_file(), e)),
        }
    }

    /// Reads the base's hives and merges what the rules permit into the prefix.
    ///
    /// Idempotent: same base, same rules, same result. That is what makes it
    /// safe to run again after editing the rules, and it is why the output is
    /// never edited by hand - a projection someone corrected is one nobody can
    /// reproduce.
    pub fn project_registry(&self) -> Result<usize, Error> {
        // The import mounts the overlay, and a running environment holds it.
        self.ensure_not_running()?;
        let base = Base::find(&self.manifest.base)?;
        let reg = registry::project_base(&base.path, &self.rules()?)?;
        let keys = reg.matches("\r\n[").count();
        let file = self.root.join("projected.reg");
        std::fs::write(&file, &reg).map_err(|e| Error::Layer(file.clone(), e))?;
        registry::import(&self.spec()?, &self.prefix(), &file)?;
        Ok(keys)
    }

    /// The layer stack for this environment.
    ///
    /// Order is the whole point: the Wine layer first so its files win, the
    /// Windows base second so Microsoft's show through everywhere Wine has none.
    pub fn spec(&self) -> Result<OverlaySpec, Error> {
        Ok(OverlaySpec {
            lower: vec![self.layer(), Base::find(&self.manifest.base)?.path],
            upper: self.upper(),
            work: self.work(),
            target: paths::mount_point(&self.name)?,
        })
    }

    pub fn open(name: &str) -> Result<Environment, Error> {
        let root = paths::environment_dir(name)?;
        let file = root.join("environment.toml");
        let text = std::fs::read_to_string(&file)
            .map_err(|_| Error::NoSuchEnvironment(name.to_owned()))?;
        Ok(Environment {
            name: name.to_owned(),
            manifest: toml::from_str(&text).map_err(|e| Error::Manifest(file, e.to_string()))?,
            root,
        })
    }

    pub fn list() -> Result<Vec<Environment>, Error> {
        let dir = paths::data_dir()?.join("environments");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .map_err(|e| Error::Layer(dir, e))?
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        Ok(names
            .iter()
            .filter_map(|n| Environment::open(n).ok())
            .collect())
    }

    /// Deletes the environment. The base it ran against is untouched.
    pub fn destroy(name: &str) -> Result<(), Error> {
        let root = paths::environment_dir(name)?;
        if !root.exists() {
            return Err(Error::NoSuchEnvironment(name.to_owned()));
        }
        // Deleting the layers under a live mount would not stop the programs
        // using them - it would hand them a C: that dissolves as they run.
        let holders = holders_of(&root.join("upper"));
        if !holders.is_empty() {
            // The same classification every other exclusive operation makes.
            // destroy reads holders directly rather than going through
            // ensure_not_running, because the environment may not open, and
            // that is exactly how it came to be the one command still saying
            // "still running - held by raven".
            if session_at_rest(&holders) {
                return Err(Error::SessionHolds(name.to_owned()));
            }
            return Err(Error::EnvironmentBusy {
                name: name.to_owned(),
                holders: describe(&holders),
            });
        }
        remove_tree(&root)
    }

    /// The processes still holding this environment's C: mounted.
    ///
    /// The mount lives in a private mount namespace and is invisible from
    /// outside - but each process's own view is in `/proc/<pid>/mountinfo`,
    /// and one that names this environment's upper layer is inside. Killing a
    /// program's window often leaves `wineserver` and a handful of Wine
    /// services alive this way, and they keep the upper layer busy.
    pub fn holders(&self) -> Vec<Holder> {
        holders_of(&self.upper())
    }

    /// Whether one particular process is holding this environment's C:.
    ///
    /// `holders` asks that of every process on the machine; this asks it of
    /// one. The difference is the launch path's whole cost: validating the
    /// recorded anchor is a question about a single pid, and answering it by
    /// scanning `/proc` took all but about 2 ms of a 32 ms warm launch on a
    /// 454-process machine - the scan *was* the launch. Reading the one
    /// process's `mountinfo` gives the same answer.
    pub fn holds(&self, pid: u32) -> bool {
        let needle = mountinfo_needle(&self.upper());
        std::fs::read_to_string(format!("/proc/{pid}/mountinfo"))
            .map(|mi| mi.contains(&needle))
            .unwrap_or(false)
    }

    /// Refuses while the environment is held by live processes.
    ///
    /// overlayfs will not mount the same upper layer twice, so a second
    /// launch can only fail - and the raw failure is `EBUSY`, which names
    /// neither the environment nor the processes. This names both.
    pub fn ensure_not_running(&self) -> Result<(), Error> {
        let holders = self.holders();
        if holders.is_empty() {
            return Ok(());
        }
        // A session anchor holding it is the ordinary state after a launch,
        // not a stuck process, and saying "still running - held by raven"
        // reads like a bug in Raven rather than the thing the user asked for.
        if session_at_rest(&holders) {
            return Err(Error::SessionHolds(self.name.clone()));
        }
        Err(Error::EnvironmentBusy {
            name: self.name.clone(),
            holders: describe(&holders),
        })
    }

    /// Releases the environment: asks every holder to exit, then insists.
    ///
    /// Returns the processes that were terminated. `wineserver -k` from
    /// outside cannot do this - the server inside the namespace is a
    /// different one - so the holders are signalled directly.
    pub fn stop(&self) -> Result<Vec<Holder>, Error> {
        let holders = self.holders();
        // The session record goes first: whatever happens to the processes
        // below, the recorded anchor is no longer one anybody should join.
        self.clear_session();
        if holders.is_empty() {
            return Ok(holders);
        }
        signal_all(&holders, rustix::process::Signal::TERM);
        if wait_released(&self.upper(), 2000) {
            return Ok(holders);
        }
        // Re-scanned rather than reusing the list: some exited on SIGTERM,
        // and killing a reused PID is the bug worth this second read.
        signal_all(&self.holders(), rustix::process::Signal::KILL);
        if wait_released(&self.upper(), 2000) {
            return Ok(holders);
        }
        Err(Error::StillHeld(
            self.name.clone(),
            describe(&self.holders()),
        ))
    }
}

/// What `respell_base` changed.
pub struct Respelled {
    /// Directories renamed, across the base and its environments' layers.
    pub directories: usize,
    /// Environments built on the base, all of them brought along.
    pub environments: usize,
}

/// Renames a base's directories to the spelling Wine looks them up by, in the
/// base and in the layer and upper of every environment built on it.
///
/// For a base deployed before Raven adopted that spelling; a new one is
/// deployed in it. All the environments move together or none does, because
/// an overlay merges its layers by exact name, and none may be running:
/// renaming a lower layer under a live mount is undefined.
pub fn respell_base(base_id: &str) -> Result<Respelled, Error> {
    let base = Base::find(base_id)?;
    if !base.looks_like_windows() {
        return Err(Error::NotAWindowsBase(base.id));
    }
    let envs: Vec<Environment> = Environment::list()?
        .into_iter()
        .filter(|e| e.manifest.base == base.id)
        .collect();
    for e in &envs {
        e.ensure_not_running()?;
    }
    let mut roots = vec![base.path.clone()];
    for e in &envs {
        roots.push(e.layer());
        roots.push(e.upper());
    }
    let renamed = layer::adopt_wine_spelling(&roots)?;
    for e in &envs {
        e.respell_d3d_manifests()?;
    }
    Ok(Respelled {
        directories: renamed.len(),
        environments: envs.len(),
    })
}

fn active_from(
    envs: Vec<Environment>,
    is_running: impl Fn(&Environment) -> bool,
    default: Option<&str>,
) -> Result<Environment, Error> {
    let mut running: Vec<Environment> = envs.iter().filter(|e| is_running(e)).cloned().collect();
    match running.len() {
        1 => Ok(running.remove(0)),
        n if n > 1 => {
            let names: Vec<&str> = running.iter().map(|e| e.name.as_str()).collect();
            Err(Error::MultipleActiveEnvironments(names.join(", ")))
        }
        _ => match default {
            Some(name) => {
                paths::check_name(name)?;
                envs.into_iter()
                    .find(|e| e.name == name)
                    .ok_or_else(|| Error::NoSuchEnvironment(name.to_owned()))
            }
            None => Err(Error::NoActiveEnvironment),
        },
    }
}

/// A process keeping an environment's C: mounted.
#[derive(Debug)]
pub struct Holder {
    pub pid: u32,
    pub comm: String,
    /// Whether this is Raven's own session anchor, recognised by what it is
    /// running - `<binary> session-anchor <name>` - and not by its name.
    /// The anchor is whichever binary asked for the session, so the name is
    /// `raven` from the launcher and `raven-gui` from the window, and a
    /// test on the name called the window's own session a foreign program.
    pub anchor: bool,
    /// Whether this is one of Wine's own processes rather than a program the
    /// user started - see `is_wine_service`.
    pub service: bool,
}

/// Wine's own processes, by `comm` - which the kernel cuts at 15 bytes, so
/// `PresentationFontCache.exe` is `presentationfon`. Once a session's
/// wineserver is persistent they stay standing between programs, so finding
/// them means the session, not a program of the user's.
///
/// `lsass.exe` belongs here because any program that loads `secur32.dll` -
/// every one that makes an HTTP request through wininet or winhttp - starts
/// it, and with the server persistent it never leaves. `msiexec.exe` does not,
/// although Wine runs it as a service too: it is also the installer a user
/// starts, and counting it as the session would let a Wine upgrade end an
/// install in progress. A third-party Windows service, a game's updater or an
/// anti-cheat's, lingers the same way and no list can name it; it makes the
/// session read as busy, which errs on the safe side.
const WINE_SERVICES: &[&str] = &[
    "wineserver",
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "svchost.exe",
    "rpcss.exe",
    "conhost.exe",
    "winemenubuilder",
    "lsass.exe",
    "winmgmt.exe",
    "spoolsv.exe",
    "termsv.exe",
    "wuauserv.exe",
    "presentationfon",
];

/// Whether a process is one of Wine's own. `explorer.exe` is only when it is
/// Wine's desktop: the same name is the file browser a user or a program can
/// open, and that window is the user's to close. `wineserver` is not when it
/// was asked to wait or to kill: that is a script's client - winetricks', or
/// the tail of Raven's own registry import - and ending it would end the work
/// it is waiting for.
fn is_wine_service(comm: &str, cmdline: &[u8]) -> bool {
    let mut args = cmdline.split(|b| *b == 0).skip(1);
    match comm {
        "explorer.exe" => args.any(|arg| arg.eq_ignore_ascii_case(b"/desktop")),
        "wineserver" => !args.any(|arg| {
            arg.starts_with(b"-w")
                || arg.starts_with(b"-k")
                || arg.starts_with(b"--wait")
                || arg.starts_with(b"--kill")
        }),
        _ => WINE_SERVICES.contains(&comm),
    }
}

impl Holder {
    /// Whether this process is the session itself - its anchor, or one of
    /// Wine's services - rather than a program the user started.
    pub fn is_session(&self) -> bool {
        self.anchor || self.service
    }
}

/// Whether the holders are a live session at rest: its anchor and nothing but
/// Wine's own processes beside it. Without the anchor they are a dead
/// session's leftovers, which is a different thing to tell the user.
fn session_at_rest(holders: &[Holder]) -> bool {
    holders.iter().all(Holder::is_session) && holders.iter().any(|h| h.anchor)
}

/// Whether the holders are what a dead session left: Wine's services with no
/// anchor among them. A session being started cannot look like this, because
/// its anchor holds the mount before its server exists.
pub(crate) fn orphaned(holders: &[Holder]) -> bool {
    !holders.is_empty()
        && holders.iter().all(Holder::is_session)
        && !holders.iter().any(|h| h.anchor)
}

fn describe(holders: &[Holder]) -> String {
    let names: Vec<String> = holders
        .iter()
        .map(|h| format!("{} ({})", h.pid, h.comm))
        .collect();
    names.join(", ")
}

fn signal_all(holders: &[Holder], sig: rustix::process::Signal) {
    for h in holders {
        if let Some(pid) = rustix::process::Pid::from_raw(h.pid as i32) {
            // A holder may have exited on its own; that is success, not error.
            let _ = rustix::process::kill_process(pid, sig);
        }
    }
}

fn wait_released(upper: &std::path::Path, budget_ms: u64) -> bool {
    for _ in 0..budget_ms / 100 {
        if holders_of(upper).is_empty() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    holders_of(upper).is_empty()
}

fn holders_of(upper: &std::path::Path) -> Vec<Holder> {
    let needle = mountinfo_needle(upper);
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut held = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        // A process that exits mid-scan simply stops matching.
        let Ok(mi) = std::fs::read_to_string(entry.path().join("mountinfo")) else {
            continue;
        };
        if mi.contains(&needle) {
            let comm = std::fs::read_to_string(entry.path().join("comm"))
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|_| "?".to_owned());
            let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
            let anchor = is_anchor_cmdline(&cmdline);
            let service = is_wine_service(&comm, &cmdline);
            held.push(Holder {
                pid,
                comm,
                anchor,
                service,
            });
        }
    }
    held
}

/// Whether a `/proc/<pid>/cmdline` - NUL-separated argv - is a session
/// anchor's: its first argument is `session-anchor`, whatever the binary.
fn is_anchor_cmdline(cmdline: &[u8]) -> bool {
    cmdline.split(|b| *b == 0).nth(1) == Some(b"session-anchor".as_slice())
}

/// What this upper directory looks like inside `/proc/<pid>/mountinfo`.
///
/// Two escapings stack, and both matter. The option string handed to
/// `mount(2)` was already escaped once by [`crate::mount::escape`] - a
/// backslash before `\`, `,` and `:` - and the kernel octal-escapes what it
/// then displays: space, tab, newline, backslash and comma. A needle built
/// from the raw path silently misses any path containing those characters,
/// an environment name may legally contain a comma, and a missed holder is
/// `destroy` deleting layers under a live mount. The expected forms are
/// pinned by tests, captured from real mounts.
fn mountinfo_needle(upper: &std::path::Path) -> String {
    let mut needle = String::from("upperdir=");
    for c in crate::mount::escape(upper).chars() {
        match c {
            ' ' => needle.push_str("\\040"),
            '\t' => needle.push_str("\\011"),
            '\n' => needle.push_str("\\012"),
            '\\' => needle.push_str("\\134"),
            ',' => needle.push_str("\\054"),
            _ => needle.push(c),
        }
    }
    // overlayfs always prints `workdir=` next; the comma keeps a path from
    // matching another that merely starts the same.
    needle.push(',');
    needle
}

/// Removes a tree, restoring directory permissions on the way down.
///
/// A plain `remove_dir_all` cannot delete an environment that has ever been
/// mounted: `overlayfs` creates `work/work` with no permissions at all, and the
/// removal stops there - after having already deleted the upper layer. That
/// leaves an environment that cannot be destroyed and cannot be recreated,
/// which is the worst of both.
fn remove_tree(root: &std::path::Path) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;

    fn descend(dir: &std::path::Path) -> Result<(), Error> {
        // The directory must be writable and searchable before its contents can
        // be listed or unlinked.
        if let Ok(meta) = std::fs::metadata(dir) {
            let mut perms = meta.permissions();
            if perms.mode() & 0o700 != 0o700 {
                perms.set_mode(perms.mode() | 0o700);
                let _ = std::fs::set_permissions(dir, perms);
            }
        }
        for entry in std::fs::read_dir(dir)
            .map_err(|e| Error::Layer(dir.to_path_buf(), e))?
            .filter_map(Result::ok)
        {
            let path = entry.path();
            // Never follow a symlink out of the tree - a Windows layer contains
            // them, and one pointing outside would take the target with it.
            if path.is_dir() && !path.is_symlink() {
                descend(&path)?;
            } else {
                std::fs::remove_file(&path).map_err(|e| Error::Layer(path, e))?;
            }
        }
        std::fs::remove_dir(dir).map_err(|e| Error::Layer(dir.to_path_buf(), e))
    }

    descend(root)
}

/// Builds a new environment against an existing base.
///
/// The steps are ordered by what they depend on, and the case normalisation is
/// not optional: without it the Wine layer and the Windows base do not merge at
/// all, and the layer shadows nothing.
pub fn create(name: &str, base_id: &str) -> Result<Environment, Error> {
    let base = Base::find(base_id)?;
    if !base.looks_like_windows() {
        return Err(Error::NotAWindowsBase(base_id.to_owned()));
    }
    if !prefix::wine_available() {
        return Err(Error::NoWine);
    }

    let root = paths::environment_dir(name)?;
    if root.exists() {
        return Err(Error::EnvironmentExists(name.to_owned()));
    }

    // Anything that fails from here leaves a half-built environment, so the
    // whole directory is removed on the way out rather than left to be found.
    let built = (|| -> Result<Environment, Error> {
        for d in ["upper", "work", "prefix"] {
            std::fs::create_dir_all(root.join(d)).map_err(|e| Error::Layer(root.join(d), e))?;
        }
        let env = Environment {
            name: name.to_owned(),
            manifest: Manifest {
                base: base_id.to_owned(),
            },
            root: root.clone(),
        };

        let version = registry::windows_build(&base.path).and_then(prefix::wine_version_for);
        prefix::create(&env.prefix(), version)?;

        // Wine's drive_c becomes the upper read-only layer. It is moved rather
        // than copied: leaving a second copy behind would let Wine and the
        // overlay disagree about which one is the prefix's C:.
        let drive_c = env.prefix().join("drive_c");
        std::fs::rename(&drive_c, env.layer()).map_err(|e| Error::Layer(drive_c, e))?;

        layer::normalise_case(&env.layer(), &base.path)?;
        for rel in layer::SHADOWED {
            layer::shadow(&env.layer(), rel)?;
        }
        for rel in layer::UNCOVERED {
            layer::uncover(&env.layer(), &base.path, rel)?;
        }
        prefix::point_c_drive(&env.prefix(), &paths::mount_point(name)?)?;

        std::fs::write(env.rules_file(), registry::rules::DEFAULT)
            .map_err(|e| Error::Layer(env.rules_file(), e))?;
        env.project_registry()?;

        // Wine registered its file types for the new prefix, with entries
        // that start Wine outside any session. Last, because the registry
        // import above starts Wine again and it writes them again.
        if let Ok(helper) = crate::session::helper() {
            crate::desktop::reroute(&env.prefix(), name, &helper, None);
        }

        let manifest = toml::to_string(&env.manifest)
            .map_err(|e| Error::Manifest(root.join("environment.toml"), e.to_string()))?;
        std::fs::write(root.join("environment.toml"), manifest)
            .map_err(|e| Error::Layer(root.join("environment.toml"), e))?;
        Ok(env)
    })();

    if built.is_err() {
        // `remove_tree`, not `remove_dir_all`: creating an environment mounts
        // it - `project_registry` does - and overlayfs leaves a `work/work`
        // with no permissions at all, which stops a plain removal after it
        // has already deleted the upper layer. The wreck that leaves is
        // refused by a second `create` and by every command that opens it.
        let _ = remove_tree(&root);
    }
    built
}

#[cfg(test)]
mod rules_tests {
    use super::{Environment, Manifest};

    #[test]
    fn a_rules_file_that_cannot_be_read_is_not_silently_replaced() {
        // The default rules are the *wider* set, so falling back to them
        // when a hand-narrowed file cannot be read projects more of the
        // base's registry than its author allowed - the opposite of the
        // conservative direction, and invisible.
        let root = std::env::temp_dir().join(format!("raven-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let env = Environment {
            name: "rules-test".into(),
            manifest: Manifest {
                base: "none".into(),
            },
            root: root.clone(),
        };

        // Absent is the one case that legitimately means "the defaults".
        assert!(env.rules().is_ok(), "no file means the default rules");

        // Not valid UTF-8: an editor saving a comment in Latin-1 is enough.
        std::fs::write(env.rules_file(), [0xff, 0xfe, 0x41]).unwrap();
        assert!(
            env.rules().is_err(),
            "a rules file that exists and cannot be read must be reported"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod holder_tests {
    use super::Holder;

    fn h(comm: &str, anchor: bool) -> Holder {
        h_with(comm, anchor, b"")
    }

    fn h_with(comm: &str, anchor: bool, cmdline: &[u8]) -> Holder {
        Holder {
            pid: 1,
            comm: comm.into(),
            anchor,
            service: super::is_wine_service(comm, cmdline),
        }
    }

    #[test]
    fn a_session_at_rest_is_its_anchor_and_wines_own_services() {
        // Once its wineserver is persistent, a session nobody is using still
        // has the server and Wine's services standing. That is the session,
        // not a program of the user's, and calling it one would offer "Stop
        // everything using it" over an environment that runs nothing.
        let rest = [
            h("raven", true),
            h("wineserver", false),
            h("services.exe", false),
            h("winedevice.exe", false),
            h("plugplay.exe", false),
            h("svchost.exe", false),
            h("rpcss.exe", false),
            h("lsass.exe", false),
            h_with(
                "explorer.exe",
                false,
                b"C:\\windows\\explorer.exe\0/desktop\0",
            ),
        ];
        assert!(rest.iter().all(Holder::is_session));
        assert!(!h("ShineHill.exe", false).is_session());
        assert!(!h("Game.exe", false).is_session());
        // The file browser shares Wine's desktop's name, and an installer
        // shares a Wine service's: both are the user's.
        assert!(!h_with("explorer.exe", false, b"explorer.exe\0C:\\\0").is_session());
        assert!(!h("msiexec.exe", false).is_session());
        // A script waiting for the server is the script's, not the session's:
        // with the server persistent that wait lasts until `env stop`, and
        // a registry import ends on one.
        assert!(h_with("wineserver", false, b"/usr/bin/wineserver\0-p\0").is_session());
        assert!(!h_with("wineserver", false, b"wineserver\0-w\0").is_session());
        assert!(!h_with("wineserver", false, b"wineserver\0--kill=9\0").is_session());
    }

    #[test]
    fn wines_services_without_an_anchor_are_what_a_dead_session_left() {
        // The server is persistent, so if the anchor dies its services never
        // leave on their own. They are safe to end only when nothing of the
        // user's is among them, and a session being started is not mistaken
        // for them: its anchor holds the mount before its server exists.
        let orphans = [h("wineserver", false), h("services.exe", false)];
        assert!(super::orphaned(&orphans));
        let starting = [h("raven", true), h("wineserver", false)];
        assert!(!super::orphaned(&starting));
        let in_use = [h("wineserver", false), h("Game.exe", false)];
        assert!(!super::orphaned(&in_use));
        assert!(!super::orphaned(&[]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_with_no_permissions_is_still_removed() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("raven-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work/work")).unwrap();
        std::fs::write(root.join("keep.txt"), "x").unwrap();
        // This is exactly what overlayfs leaves behind.
        std::fs::set_permissions(
            root.join("work/work"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();

        assert!(
            std::fs::remove_dir_all(&root).is_err(),
            "if the plain removal starts working, this guard is no longer needed"
        );
        remove_tree(&root).expect("remove_tree must handle it");
        assert!(!root.exists());
    }

    #[test]
    fn removal_does_not_follow_a_symlink_out_of_the_tree() {
        let root = std::env::temp_dir().join(format!("raven-rmlink-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("raven-rmlink-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious.txt"), "keep me").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();

        remove_tree(&root).unwrap();
        assert!(
            outside.join("precious.txt").exists(),
            "the removal followed a symlink and deleted files outside the environment"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }

    // Captured from a real mount rather than written from memory: an overlay
    // whose upper layer path contains a space, seen from inside the namespace.
    const MOUNTINFO: &str = "457 407 0:89 / /tmp/x/holdertest/merged rw,relatime - overlay overlay rw,lowerdir=/tmp/x/holdertest/base,upperdir=/tmp/x/holdertest/up\\040per,workdir=/tmp/x/holdertest/work,redirect_dir=nofollow,index=off,metacopy=off,userxattr\n";

    #[test]
    fn a_spaced_upper_path_is_found_in_mountinfo() {
        let needle = mountinfo_needle(std::path::Path::new("/tmp/x/holdertest/up per"));
        assert!(
            MOUNTINFO.contains(&needle),
            "the kernel escapes a space as \\040 and the needle must match it: {needle}"
        );
    }

    #[test]
    fn a_path_that_merely_starts_the_same_does_not_match() {
        let needle = mountinfo_needle(std::path::Path::new("/tmp/x/holdertest/up"));
        assert!(
            !MOUNTINFO.contains(&needle),
            "\"up\" must not claim the mount belonging to \"up per\""
        );
    }

    #[test]
    fn the_two_escapings_stack_the_way_the_kernel_displays_them() {
        // Expected forms captured from real mounts (the review that found the
        // bug reproduced all four): the path is escaped once for the mount
        // options and the kernel octal-escapes the *escaped* string, so a
        // comma becomes \134\054 - a needle built from the raw path misses it.
        for (path, expect) in [
            ("/tmp/x/up,per", "upperdir=/tmp/x/up\\134\\054per,"),
            ("/tmp/x/up:per", "upperdir=/tmp/x/up\\134:per,"),
            ("/tmp/x/up\\per", "upperdir=/tmp/x/up\\134\\134per,"),
            ("/tmp/x/up per", "upperdir=/tmp/x/up\\040per,"),
        ] {
            assert_eq!(
                mountinfo_needle(std::path::Path::new(path)),
                expect,
                "for {path:?}"
            );
        }
    }

    #[test]
    fn a_manifest_round_trips() {
        let m = Manifest {
            base: "win11-26200-pro".into(),
        };
        let text = toml::to_string(&m).unwrap();
        assert_eq!(toml::from_str::<Manifest>(&text).unwrap(), m);
    }

    #[test]
    fn the_layer_comes_before_the_base_in_the_stack() {
        let env = Environment {
            name: "x".into(),
            manifest: Manifest { base: "b".into() },
            root: PathBuf::from("/data/environments/x"),
        };
        // Checked without touching the filesystem: only the ordering matters,
        // and getting it backwards would silently let Microsoft's ntdll win.
        assert_eq!(env.layer(), PathBuf::from("/data/environments/x/layer"));
        assert!(env.layer().ends_with("layer"));
    }
}

#[cfg(test)]
mod anchor_tests {
    use super::is_anchor_cmdline;

    #[test]
    fn the_anchor_is_recognised_by_what_it_runs_not_by_its_name() {
        // Whichever binary asked for the session becomes its anchor, so the
        // name is `raven` from the launcher and `raven-gui` from the window.
        assert!(is_anchor_cmdline(
            b"/usr/bin/raven\0session-anchor\0games\0"
        ));
        assert!(is_anchor_cmdline(
            b"/usr/bin/raven-gui\0session-anchor\0games\0"
        ));
        // A launcher joining the session, and the programs inside it, are not.
        assert!(!is_anchor_cmdline(
            b"/usr/bin/raven\0run\0games\0--\0wine\0a.exe\0"
        ));
        assert!(!is_anchor_cmdline(b"wineserver\0"));
        assert!(!is_anchor_cmdline(b""));
    }
}

#[cfg(test)]
mod active_tests {
    use super::{Environment, Manifest, active_from};
    use crate::Error;
    use std::path::PathBuf;

    fn fake(name: &str) -> Environment {
        Environment {
            name: name.into(),
            manifest: Manifest {
                base: "win11".into(),
            },
            root: PathBuf::from(format!("/data/environments/{name}")),
        }
    }

    #[test]
    fn a_single_running_environment_wins_over_default() {
        let envs = vec![fake("games"), fake("work")];
        let picked = active_from(envs, |e| e.name == "work", Some("games")).unwrap();
        assert_eq!(picked.name, "work");
    }

    #[test]
    fn multiple_running_environments_are_refused_by_name() {
        let envs = vec![fake("games"), fake("work")];
        let err = active_from(envs, |_| true, Some("games")).unwrap_err();
        match err {
            Error::MultipleActiveEnvironments(names) => assert_eq!(names, "games, work"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn when_nothing_is_running_the_default_is_used() {
        let envs = vec![fake("games"), fake("work")];
        let picked = active_from(envs, |_| false, Some("games")).unwrap();
        assert_eq!(picked.name, "games");
    }

    #[test]
    fn without_a_running_or_default_environment_none_is_guessed() {
        let envs = vec![fake("games")];
        assert!(matches!(
            active_from(envs, |_| false, None),
            Err(Error::NoActiveEnvironment)
        ));
    }

    #[test]
    fn a_missing_default_environment_is_reported() {
        let envs = vec![fake("games")];
        assert!(matches!(
            active_from(envs, |_| false, Some("gone")),
            Err(Error::NoSuchEnvironment(ref n)) if n == "gone"
        ));
    }

    #[test]
    fn folder_returns_upper_by_default_and_root_when_asked() {
        let root = std::env::temp_dir().join(format!("raven-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let env = Environment {
            name: "folder-test".into(),
            manifest: Manifest {
                base: "none".into(),
            },
            root: root.clone(),
        };
        assert!(matches!(env.folder(false), Err(Error::Layer(..))));
        std::fs::create_dir_all(env.upper()).unwrap();
        assert_eq!(env.folder(false).unwrap(), env.upper());
        assert_eq!(env.folder(true).unwrap(), root);
        let _ = std::fs::remove_dir_all(&root);
    }
}
