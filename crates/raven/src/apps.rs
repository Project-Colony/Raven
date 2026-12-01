//! The Windows programs installed in an environment, listed and uninstalled
//! through Wine's own `uninstaller`.
//!
//! `uninstaller` reads the `Uninstall` keys Windows' list of installed apps
//! reads, under HKLM, its 32-bit view and HKCU, and leaves out system
//! components. It removes a program as Windows does: with its
//! `UninstallString`, or with `msiexec /x{key}` for one that Windows Installer
//! put there. Raven runs it inside the environment instead of reading the
//! registry files itself: while a session runs, its wineserver holds the
//! registry and writes `system.reg` and `user.reg` out only now and then.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::{Error, env::Environment};

/// One program, as `uninstaller --list` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// Its key under `Uninstall`, which `uninstaller --remove` takes.
    pub key: String,
    /// The name it shows.
    pub name: String,
}

/// The programs installed in `env`, by name.
///
/// The environment's session is started for this if it is not running, and
/// stopped again afterwards.
pub fn list(env: &Environment) -> Result<Vec<App>, Error> {
    let was_running = env.session().is_some();
    let apps = listed(env);
    if !was_running {
        let _ = env.stop();
    }
    apps
}

/// The program of `env` that `query` names: its key, its exact name, or a part
/// of its name no other program has. The session it starts for this is left
/// running when a program is found, for [`uninstall`] to use.
pub fn find(env: &Environment, query: &str) -> Result<App, Error> {
    let was_running = env.session().is_some();
    let found = listed(env).and_then(|apps| resolve(&env.name, &apps, query).cloned());
    if found.is_err() && !was_running {
        let _ = env.stop();
    }
    found
}

/// Runs `app`'s uninstaller in `env` and waits for it. The uninstaller's own
/// window asks before it removes anything. When the uninstaller itself is
/// gone, Wine offers to take the program off the list.
pub fn uninstall(env: &Environment, app: &App) -> Result<(), Error> {
    // `--silent` keeps Wine's own messages on the terminal instead of in a
    // message box; the uninstaller's window is not affected.
    let status = uninstaller(env, &["--silent", "--remove", &app.key])?
        .status()
        .map_err(|e| Error::Tool("wine uninstaller", e))?;
    if !status.success() {
        return Err(Error::ToolFailed(
            "wine uninstaller",
            crate::i18n::tf("tool_exited", &[("status", &status)]),
        ));
    }
    Ok(())
}

/// `wine uninstaller` with `args`, run in `env` through `raven run`.
fn uninstaller(env: &Environment, args: &[&str]) -> Result<Command, Error> {
    let mut cmd = Command::new(crate::session::helper()?);
    cmd.args(["run", &env.name, "--", "wine", "uninstaller"])
        .args(args);
    Ok(cmd)
}

/// What `uninstaller --list` prints, read.
fn listed(env: &Environment) -> Result<Vec<App>, Error> {
    // Into a file, not a pipe: the first program of a session starts Wine's
    // services, which inherit its output and last as long as the session, so
    // a pipe would never be closed.
    let fail = |e| Error::Tool("wine uninstaller", e);
    let dir = crate::paths::cache_dir()?;
    std::fs::create_dir_all(&dir).map_err(fail)?;
    let file: PathBuf = dir.join(format!("uninstaller-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let out = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
            .map_err(fail)?
    };
    let status = uninstaller(env, &["--list"])?
        // The list goes to stderr, with Wine's own messages, which this
        // leaves out.
        .env("WINEDEBUG", "-all")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(out)
        .status();
    let printed = std::fs::read(&file);
    let _ = std::fs::remove_file(&file);
    let status = status.map_err(fail)?;
    if !status.success() {
        return Err(Error::ToolFailed(
            "wine uninstaller",
            crate::i18n::tf("tool_exited", &[("status", &status)]),
        ));
    }
    Ok(parse_list(&printed.map_err(fail)?))
}

/// The `key|||name` lines of `uninstaller --list`.
///
/// shortcut: Wine prints the list in the Windows code page it sets for it,
/// 1252, read here as Latin-1: a name with a character outside Latin-1 shows
/// that character as Wine printed it.
fn parse_list(printed: &[u8]) -> Vec<App> {
    let text: String = printed.iter().map(|&b| char::from(b)).collect();
    text.lines()
        .filter_map(|line| line.trim_end_matches('\r').split_once("|||"))
        .map(|(key, name)| App {
            key: key.to_owned(),
            name: name.to_owned(),
        })
        .collect()
}

/// The program in `apps` that `query` names: a key or a name given exactly,
/// without regard to case, or else a part of a name that only one has.
fn resolve<'a>(env: &str, apps: &'a [App], query: &str) -> Result<&'a App, Error> {
    let query = query.trim();
    let low = query.to_lowercase();
    let exact: Vec<&App> = apps
        .iter()
        .filter(|a| a.key.eq_ignore_ascii_case(query) || a.name.to_lowercase() == low)
        .collect();
    let candidates = if exact.is_empty() && !low.is_empty() {
        apps.iter()
            .filter(|a| a.name.to_lowercase().contains(&low))
            .collect()
    } else {
        exact
    };
    match candidates.as_slice() {
        [one] => Ok(one),
        [] => Err(Error::NoSuchApp {
            env: env.to_owned(),
            app: query.to_owned(),
        }),
        many => Err(Error::MultipleApps {
            query: query.to_owned(),
            matches: many
                .iter()
                .map(|a| format!("{} ({})", a.name, a.key))
                .collect::<Vec<_>>()
                .join(", "),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(key: &str, name: &str) -> App {
        App {
            key: key.into(),
            name: name.into(),
        }
    }

    #[test]
    fn the_list_is_read_out_of_what_wine_prints_around_it() {
        let printed = b"MESA-EGL: warning: pci id for fd 33\n\
            {9A3C-11}|||7-Zip 24.08 (x64)\r\n\
            Steam|||Steam\n\
            Caf\xe9|||Caf\xe9 Studio\n";
        assert_eq!(
            parse_list(printed),
            [
                app("{9A3C-11}", "7-Zip 24.08 (x64)"),
                app("Steam", "Steam"),
                app("Caf\u{e9}", "Caf\u{e9} Studio"),
            ]
        );
        assert!(parse_list(b"").is_empty());
    }

    #[test]
    fn a_program_is_named_by_key_name_or_a_part_only_it_has() {
        let apps = [
            app("{A1}", "LibreOffice 24.8"),
            app("Steam", "Steam"),
            app("{B2}", "Steam Link"),
            app("Office", "Microsoft Office"),
        ];
        let named = |q| resolve("games", &apps, q).map(|a| a.key.clone());
        assert_eq!(named("{a1}").unwrap(), "{A1}", "a key, without case");
        assert_eq!(
            named("steam").unwrap(),
            "Steam",
            "an exact name beats a part of another"
        );
        assert_eq!(named("libre").unwrap(), "{A1}");
        assert_eq!(
            named("office").unwrap(),
            "Office",
            "the key Office, not every name with office in it"
        );
        assert!(matches!(
            named("off"),
            Err(Error::MultipleApps { matches, .. }) if matches.contains("{A1}") && matches.contains("Office")
        ));
        assert!(matches!(named("gimp"), Err(Error::NoSuchApp { .. })));
        assert!(matches!(named("  "), Err(Error::NoSuchApp { .. })));
    }
}
