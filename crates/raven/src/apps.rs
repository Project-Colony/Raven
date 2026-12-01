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
    stop_if_idle(env, was_running);
    apps
}

/// The program of `env` that `query` names: its key, its exact name, or a part
/// of its name no other program has. The session it starts for this is left
/// running when a program is found, for [`uninstall`] to use.
pub fn find(env: &Environment, query: &str) -> Result<App, Error> {
    let was_running = env.session().is_some();
    let found = listed(env).and_then(|apps| resolve(&env.name, &apps, query).cloned());
    if found.is_err() {
        stop_if_idle(env, was_running);
    }
    found
}

/// Stops the session started for a listing, unless something of the user's
/// joined it meanwhile: a program started from a shortcut while the list was
/// being read is not this command's to end.
fn stop_if_idle(env: &Environment, was_running: bool) {
    if !was_running && env.holders().iter().all(crate::env::Holder::is_session) {
        let _ = env.stop();
    }
}

/// Runs `app`'s uninstaller in `env` and waits for it. Most uninstallers ask
/// before they remove anything.
///
/// Wine's `uninstaller` exits with 0 whatever happened, so this cannot tell a
/// finished uninstall from one that never started.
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

/// Takes `app` off the list of installed programs without running anything:
/// for a program whose uninstaller is gone. Wine's `uninstaller` asks whether
/// to do this when it cannot start one, but in Wine 11 its answer is lost: it
/// deletes the key through a handle it has already closed.
///
/// `--list` does not say where the key is, so it is deleted from every place
/// Wine's `uninstaller` reads: HKLM, its 32-bit view, and HKCU.
pub fn remove_entry(env: &Environment, app: &App) -> Result<(), Error> {
    let key = format!(
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{}",
        app.key
    );
    let mut removed = false;
    for (root, view) in [("HKLM", None), ("HKLM", Some("/reg:32")), ("HKCU", None)] {
        let mut cmd = Command::new(crate::session::helper()?);
        cmd.args(["run", &env.name, "--", "wine", "reg", "delete"])
            .arg(format!(r"{root}\{key}"))
            .arg("/f")
            .args(view)
            .env("WINEDEBUG", "-all")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // A key that is not in one place fails there, which is expected.
        removed |= cmd.status().is_ok_and(|s| s.success());
    }
    if removed {
        Ok(())
    } else {
        Err(Error::ToolFailed(
            "wine reg delete",
            crate::i18n::tf("tool_exited", &[("status", &1)]),
        ))
    }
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
    let printed = printed.map_err(fail)?;
    if !status.success() {
        // `raven run` reports why it could not start, such as Wine having
        // changed under a running program, on the same stderr.
        let why: Vec<String> = String::from_utf8_lossy(&printed)
            .lines()
            .filter(|l| !l.contains("|||") && !l.trim().is_empty())
            .map(str::to_owned)
            .collect();
        let exited = crate::i18n::tf("tool_exited", &[("status", &status)]);
        return Err(Error::ToolFailed(
            "wine uninstaller",
            if why.is_empty() {
                exited
            } else {
                format!("{exited}: {}", why.join("; "))
            },
        ));
    }
    Ok(parse_list(&printed))
}

/// The `key|||name` lines of `uninstaller --list`, in the order Wine gives
/// them, which is by name.
///
/// shortcut: Wine prints the list in code page 1252. A character 1252 has a
/// near match for is printed as that, so a key holding one does not reach
/// `--remove` unchanged. A program whose name holds a character with no match
/// is cut short at it and its line glued to the next one: only the last two
/// fields of a line are taken, so it is left out rather than taking the next
/// one's key. Programs with such names need Wine to print the list in UTF-8.
fn parse_list(printed: &[u8]) -> Vec<App> {
    let text: String = printed.iter().map(|&b| cp1252(b)).collect();
    text.lines()
        .filter_map(|line| {
            let mut fields = line.trim_end_matches('\r').rsplitn(3, "|||");
            let name = fields.next()?;
            let key = fields.next()?;
            Some(App {
                key: key.to_owned(),
                // Whatever an installer wrote: nothing in it may move the
                // terminal's cursor.
                name: name
                    .chars()
                    .map(|c| if c.is_control() { '?' } else { c })
                    .collect(),
            })
        })
        .collect()
}

/// One byte of code page 1252 as the character it stands for. It is Latin-1
/// except for 0x80 to 0x9F, where Latin-1 has control characters and 1252 has
/// the typographic ones a program's name uses, such as ’ – ™ €.
fn cp1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    match byte {
        0x80..=0x9f => HIGH[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

/// `text` with control characters replaced, to print a key.
pub fn shown(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The program in `apps` that `query` names: a key or a name given exactly,
/// without regard to case, or else a part of a name that only one has.
///
/// One key can be listed twice, once in HKLM and once in HKCU. `--remove`
/// takes the first program of the list with that key, so that is the one
/// returned, and two matches with one key are one match.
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
    let mut unique: Vec<&App> = Vec::new();
    for app in candidates {
        let first = apps
            .iter()
            .find(|a| a.key.eq_ignore_ascii_case(&app.key))
            .unwrap_or(app);
        if !unique
            .iter()
            .any(|u| u.key.eq_ignore_ascii_case(&first.key))
        {
            unique.push(first);
        }
    }
    let candidates = unique;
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
                .map(|a| format!("{} ({})", a.name, shown(&a.key)))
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
            Caf\xe9|||Caf\xe9 Studio \x96 Pro\x99\n\
            Bad|||Esc\x1b[2Jape\n";
        assert_eq!(
            parse_list(printed),
            [
                app("{9A3C-11}", "7-Zip 24.08 (x64)"),
                app("Steam", "Steam"),
                app("Caf\u{e9}", "Caf\u{e9} Studio \u{2013} Pro\u{2122}"),
                app("Bad", "Esc?[2Jape"),
            ]
        );
        assert!(parse_list(b"").is_empty());
    }

    #[test]
    fn a_name_wine_could_not_print_does_not_take_the_next_ones_key() {
        // Wine stops a line at a character code page 1252 has nothing for,
        // and the next entry follows on the same line.
        let printed = b"{GAME}|||{WINRAR}|||WinRAR 7.0\nSteam|||Steam\n";
        assert_eq!(
            parse_list(printed),
            [app("{WINRAR}", "WinRAR 7.0"), app("Steam", "Steam")]
        );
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

    #[test]
    fn one_key_listed_twice_is_one_program_the_first_wine_lists() {
        // The same key in HKLM and HKCU, sorted by name as Wine lists them.
        let apps = [
            app("K", "Foo 1.0"),
            app("Other", "Foo Bar"),
            app("k", "Foo 2.0"),
        ];
        let named = |q| resolve("games", &apps, q).map(|a| a.name.clone());
        assert_eq!(
            named("Foo 2.0").unwrap(),
            "Foo 1.0",
            "what --remove would run"
        );
        assert_eq!(named("k").unwrap(), "Foo 1.0");
        // Two keys among the matches are still two programs.
        assert!(matches!(named("foo"), Err(Error::MultipleApps { .. })));
    }
}
