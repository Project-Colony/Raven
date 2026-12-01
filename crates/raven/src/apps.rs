//! Listing and uninstalling Windows applications recorded in an environment.
//!
//! Windows installers register each application under the `Uninstall` key of
//! `HKLM` (`system.reg`) and `HKCU` (`user.reg`), storing its display name,
//! version, and the command line that removes both its files and its registry
//! entries. Raven reads those keys offline and runs the registered uninstaller
//! inside the environment's session.

use std::path::Path;
use std::process::Command;

use crate::{Error, env::Environment, shortcut};

const UNINSTALL_64: &str = r"software\\microsoft\\windows\\currentversion\\uninstall\\";
const UNINSTALL_32: &str =
    r"software\\wow6432node\\microsoft\\windows\\currentversion\\uninstall\\";

/// Where in the registry the application was registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    System,
    System32,
    User,
}

/// One installed Windows application read from `Uninstall\...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledApp {
    pub key: String,
    pub name: String,
    pub version: Option<String>,
    pub publisher: Option<String>,
    pub location: Option<String>,
    pub uninstall_string: Option<String>,
    pub quiet_uninstall_string: Option<String>,
    pub windows_installer: bool,
    pub system_component: bool,
    pub parent_key: Option<String>,
    pub no_remove: bool,
    pub scope: Scope,
    pub(crate) reg_section: String,
}

impl InstalledApp {
    /// Whether this entry belongs in the standard user-facing list, matching
    /// Windows' Installed Apps / Add or Remove Programs filter.
    pub fn is_user_facing(&self) -> bool {
        !self.name.is_empty()
            && !self.system_component
            && self.parent_key.is_none()
            && !self.no_remove
            && (self.uninstall_string.is_some() || self.quiet_uninstall_string.is_some())
    }
}

/// Lists installed applications registered in `env`.
///
/// With `include_all` false, hides internal system components, sub-updates,
/// and entries with no uninstaller; with `include_all` true, returns every
/// named entry.
pub fn list(env: &Environment, include_all: bool) -> Result<Vec<InstalledApp>, Error> {
    let mut all = Vec::new();
    let system_reg = env.prefix().join("system.reg");
    if let Some(text) = read_optional(&system_reg)? {
        all.extend(parse_reg(&text, Scope::System, Scope::System32));
    }
    let user_reg = env.prefix().join("user.reg");
    if let Some(text) = read_optional(&user_reg)? {
        all.extend(parse_reg(&text, Scope::User, Scope::User));
    }
    all.retain(|app| {
        if include_all {
            !app.name.is_empty()
        } else {
            app.is_user_facing()
        }
    });
    all.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.version.cmp(&b.version))
            .then_with(|| a.key.cmp(&b.key))
    });
    Ok(all)
}

fn read_optional(path: &Path) -> Result<Option<String>, Error> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Layer(path.to_path_buf(), e)),
    }
}

/// Finds the unique application matching `query` (by exact name/key first,
/// then case-insensitive substring of the display name or key). User-facing
/// applications are checked before hidden system components so a hidden entry
/// never makes a visible name ambiguous.
pub fn resolve<'a>(
    env_name: &str,
    apps: &'a [InstalledApp],
    query: &str,
) -> Result<&'a InstalledApp, Error> {
    let needle = query.trim();
    if needle.is_empty() {
        return Err(Error::NoSuchApp {
            env: env_name.to_owned(),
            app: query.to_owned(),
        });
    }

    let exact_match = |a: &InstalledApp| {
        a.name.eq_ignore_ascii_case(needle) || a.key.eq_ignore_ascii_case(needle)
    };
    let needle_low = needle.to_ascii_lowercase();
    let partial_match = |a: &InstalledApp| {
        a.name.to_ascii_lowercase().contains(&needle_low)
            || a.key.to_ascii_lowercase().contains(&needle_low)
    };

    for (only_visible, pred) in [
        (true, &exact_match as &dyn Fn(&InstalledApp) -> bool),
        (false, &exact_match),
        (true, &partial_match),
        (false, &partial_match),
    ] {
        let matches: Vec<&InstalledApp> = apps
            .iter()
            .filter(|a| (!only_visible || a.is_user_facing()) && pred(a))
            .collect();
        if let Some(picked) = pick_unique(needle, &matches)? {
            return Ok(picked);
        }
    }

    Err(Error::NoSuchApp {
        env: env_name.to_owned(),
        app: query.to_owned(),
    })
}

fn pick_unique<'a>(
    query: &str,
    matches: &[&'a InstalledApp],
) -> Result<Option<&'a InstalledApp>, Error> {
    match matches {
        [] => Ok(None),
        [one] => Ok(Some(*one)),
        many => {
            let names: Vec<&str> = many.iter().map(|a| a.name.as_str()).collect();
            Err(Error::MultipleApps {
                query: query.to_owned(),
                matches: names.join(", "),
            })
        }
    }
}

/// Runs `app`'s registered Windows uninstaller inside `env`'s session.
pub fn uninstall(env: &Environment, app: &InstalledApp, quiet: bool) -> Result<(), Error> {
    let cmd_line = if quiet {
        app.quiet_uninstall_string
            .as_deref()
            .or(app.uninstall_string.as_deref())
    } else {
        app.uninstall_string
            .as_deref()
            .or(app.quiet_uninstall_string.as_deref())
    }
    .ok_or_else(|| Error::NoUninstaller(app.name.clone()))?;

    let plan = build_plan(cmd_line, app.windows_installer, quiet)
        .ok_or_else(|| Error::NoUninstaller(app.name.clone()))?;

    let cwd = match &plan {
        UninstallPlan::Direct { program, .. } => {
            if starts_with_c_drive(program) {
                let Some((root, file)) = shortcut::locate(&shortcut::roots(env), program) else {
                    return Err(Error::UninstallerMissing {
                        app: app.name.clone(),
                        path: program.clone(),
                    });
                };
                shortcut::own_directory(env, root.as_deref(), &file)
            } else {
                None
            }
        }
        UninstallPlan::Shell { .. } => None,
    };

    let mut cmd = Command::new(crate::session::helper()?);
    cmd.arg("run").arg(&env.name);
    if let Some(dir) = &cwd {
        cmd.arg("--cwd").arg(dir);
    }
    cmd.arg("--").arg("wine");
    match plan {
        UninstallPlan::Direct { program, args } => {
            cmd.arg(program).args(args);
        }
        UninstallPlan::Shell { line } => {
            cmd.args(["cmd", "/c", &line]);
        }
    }

    let status = cmd.status().map_err(|e| Error::Tool("raven", e))?;
    if !status.success() {
        return Err(Error::ToolFailed(
            "uninstall",
            crate::i18n::tf("tool_exited", &[("status", &status)]),
        ));
    }
    Ok(())
}

/// Removes `app`'s `Uninstall` registry entry from `env` without running an
/// uninstaller — for stale entries whose uninstaller binary is gone.
///
/// Edits `system.reg`/`user.reg` atomically while the environment is stopped, or
/// deletes the key through `wine reg delete` while a session holds the prefix.
pub fn remove_entry(env: &Environment, app: &InstalledApp) -> Result<(), Error> {
    if env.holders().is_empty() {
        let reg_name = match app.scope {
            Scope::User => "user.reg",
            Scope::System | Scope::System32 => "system.reg",
        };
        let reg = env.prefix().join(reg_name);
        let text = std::fs::read_to_string(&reg).map_err(|e| Error::Layer(reg.clone(), e))?;
        let updated = remove_section(&text, &app.reg_section);
        if updated != text {
            crate::registry::text::write_atomic(&reg, &updated)?;
        }
        return Ok(());
    }

    let hive = match app.scope {
        Scope::User => "HKCU",
        Scope::System | Scope::System32 => "HKLM",
    };
    let key_path = format!("{hive}\\{}", app.reg_section.replace(r"\\", r"\"));
    let status = Command::new(crate::session::helper()?)
        .args([
            "run", &env.name, "--", "wine", "reg", "delete", &key_path, "/f",
        ])
        .status()
        .map_err(|e| Error::Tool("raven", e))?;
    if !status.success() {
        return Err(Error::ToolFailed(
            "wine reg delete",
            crate::i18n::tf("tool_exited", &[("status", &status)]),
        ));
    }
    Ok(())
}

pub(crate) fn remove_section(text: &str, section: &str) -> String {
    let mut out = Vec::new();
    let mut skipping = false;
    for line in text.lines() {
        if line.starts_with('[') {
            skipping = line
                .rfind(']')
                .is_some_and(|end| line[1..end].eq_ignore_ascii_case(section));
        }
        if !skipping {
            out.push(line);
        }
    }
    let mut s = out.join("\n");
    if !s.is_empty() {
        s.push('\n');
    }
    s
}

#[derive(Debug, PartialEq, Eq)]
enum UninstallPlan {
    Direct { program: String, args: Vec<String> },
    Shell { line: String },
}

fn build_plan(cmd_line: &str, windows_installer: bool, quiet: bool) -> Option<UninstallPlan> {
    let trimmed = cmd_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    // `REG_EXPAND_SZ` strings may carry `%ProgramFiles%` or `%LocalAppData%`;
    // `wine` does not expand those in argv, while `cmd /c` does.
    if has_env_var(trimmed) {
        return Some(UninstallPlan::Shell {
            line: trimmed.to_owned(),
        });
    }
    let (program, rest) = split_program(trimmed)?;
    let mut args = split_args(rest);
    if is_msi(windows_installer, &program) {
        rewrite_msi_args(&mut args, quiet);
    }
    Some(UninstallPlan::Direct { program, args })
}

fn has_env_var(s: &str) -> bool {
    if let Some(first) = s.find('%') {
        s[first + 1..].contains('%')
    } else {
        false
    }
}

fn starts_with_c_drive(path: &str) -> bool {
    path.strip_prefix(['C', 'c'])
        .is_some_and(|rest| rest.starts_with(':'))
}

fn is_msi(windows_installer: bool, program: &str) -> bool {
    if windows_installer {
        return true;
    }
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program);
    name.eq_ignore_ascii_case("msiexec.exe") || name.eq_ignore_ascii_case("msiexec")
}

fn rewrite_msi_args(args: &mut Vec<String>, quiet: bool) {
    for arg in args.iter_mut() {
        if let Some(rest) = arg
            .strip_prefix("/I")
            .or_else(|| arg.strip_prefix("/i"))
            .or_else(|| arg.strip_prefix("-I"))
            .or_else(|| arg.strip_prefix("-i"))
        {
            *arg = format!("/X{rest}");
        }
    }
    let has_quiet = args.iter().any(|a| {
        let low = a.to_ascii_lowercase();
        low.starts_with("/q") || low.starts_with("-q")
    });
    if quiet && !has_quiet {
        args.push("/qn".to_owned());
    }
}

/// Splits a Windows command line into `(program, remaining_args_str)`,
/// handling both quoted paths and unquoted paths containing spaces up to
/// `.exe`.
fn split_program(line: &str) -> Option<(String, &str)> {
    let line = line.trim_start();
    if line.is_empty() {
        return None;
    }
    if let Some(after_quote) = line.strip_prefix('"') {
        if let Some(end) = after_quote.find('"') {
            let program = after_quote[..end].to_owned();
            let rest = after_quote[end + 1..].trim_start();
            return (!program.is_empty()).then_some((program, rest));
        }
        let program = after_quote.to_owned();
        return (!program.is_empty()).then_some((program, ""));
    }

    let low = line.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(pos) = low[search_from..].find(".exe") {
        let end = search_from + pos + 4;
        if end == line.len() || line[end..].starts_with(char::is_whitespace) {
            return Some((line[..end].to_owned(), line[end..].trim_start()));
        }
        search_from = end;
    }

    match line.find(char::is_whitespace) {
        Some(idx) => Some((line[..idx].to_owned(), line[idx..].trim_start())),
        None => Some((line.to_owned(), "")),
    }
}

fn split_args(rest: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut token_started = false;
    for ch in rest.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                token_started = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if token_started {
                    args.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            c => {
                current.push(c);
                token_started = true;
            }
        }
    }
    if token_started {
        args.push(current);
    }
    args
}

/// Parses `Uninstall\...` sections out of a Wine `.reg` file.
pub(crate) fn parse_reg(text: &str, scope64: Scope, scope32: Scope) -> Vec<InstalledApp> {
    let mut apps = Vec::new();
    let mut current: Option<InstalledApp> = None;
    let mut pending = String::new();

    let flush_line = |line: &str, app: &mut InstalledApp| {
        if let Some((key, val)) = parse_value_line(line) {
            apply_value(app, &key, val);
        }
    };

    for raw in text.lines() {
        let trimmed_end = raw.trim_end_matches('\r');
        if !pending.is_empty() {
            let piece = trimmed_end.trim_start();
            if let Some(cont) = piece.strip_suffix('\\') {
                pending.push_str(cont);
                continue;
            }
            pending.push_str(piece);
            if let Some(app) = current.as_mut() {
                flush_line(&pending, app);
            }
            pending.clear();
            continue;
        }

        if trimmed_end.starts_with('[') {
            if let Some(app) = current.take() {
                apps.push(app);
            }
            current = parse_section_header(trimmed_end, scope64, scope32);
            continue;
        }

        let Some(app) = current.as_mut() else {
            continue;
        };
        let t = trimmed_end.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if !t.ends_with('"') && t.ends_with('\\') {
            pending.push_str(&t[..t.len() - 1]);
            continue;
        }
        flush_line(t, app);
    }

    if let Some(app) = current.as_mut()
        && !pending.is_empty()
    {
        flush_line(&pending, app);
    }
    if let Some(app) = current {
        apps.push(app);
    }
    apps
}

fn parse_section_header(line: &str, scope64: Scope, scope32: Scope) -> Option<InstalledApp> {
    let end = line.rfind(']')?;
    let path = &line[1..end];
    let low = path.to_ascii_lowercase();
    let (key, scope) = if let Some(rest) = low.strip_prefix(UNINSTALL_64) {
        (&path[path.len() - rest.len()..], scope64)
    } else {
        let rest = low.strip_prefix(UNINSTALL_32)?;
        (&path[path.len() - rest.len()..], scope32)
    };
    if key.is_empty() || key.contains(r"\\") {
        return None;
    }
    Some(InstalledApp {
        key: unescape_reg_str(key),
        name: String::new(),
        version: None,
        publisher: None,
        location: None,
        uninstall_string: None,
        quiet_uninstall_string: None,
        windows_installer: false,
        system_component: false,
        parent_key: None,
        no_remove: false,
        scope,
        reg_section: path.to_owned(),
    })
}

enum RegValue {
    Str(String),
    Dword(u32),
}

fn parse_value_line(line: &str) -> Option<(String, RegValue)> {
    let rest = line.strip_prefix('"')?;
    let (name, after_name) = read_quoted(rest)?;
    let raw = after_name.strip_prefix('=')?;
    let val = if let Some(after_q) = raw.strip_prefix('"') {
        let (s, _) = read_quoted(after_q)?;
        RegValue::Str(s)
    } else if let Some(after_str) = strip_str_prefix(raw) {
        let after_q = after_str.strip_prefix('"')?;
        let (s, _) = read_quoted(after_q)?;
        RegValue::Str(s)
    } else if let Some(hex) = raw.strip_prefix("dword:") {
        let n = u32::from_str_radix(hex.trim(), 16).ok()?;
        RegValue::Dword(n)
    } else {
        let hex = strip_hex_str_prefix(raw)?;
        RegValue::Str(decode_utf16le_hex(hex)?)
    };
    Some((name, val))
}

fn strip_str_prefix(raw: &str) -> Option<&str> {
    raw.strip_prefix("str(1):")
        .or_else(|| raw.strip_prefix("str(2):"))
}

fn strip_hex_str_prefix(raw: &str) -> Option<&str> {
    raw.strip_prefix("hex(1):")
        .or_else(|| raw.strip_prefix("hex(2):"))
}

fn read_quoted(s: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, &s[i + 1..])),
            '\\' => {
                let (_, next) = chars.next()?;
                match next {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
    }
    None
}

fn unescape_reg_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            out.push(next);
        } else {
            out.push(ch);
        }
    }
    out
}

fn decode_utf16le_hex(hex: &str) -> Option<String> {
    let mut bytes = Vec::new();
    for part in hex.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        bytes.push(u8::from_str_radix(part, 16).ok()?);
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .take_while(|&u| u != 0)
        .collect();
    Some(String::from_utf16_lossy(&units))
}

fn apply_value(app: &mut InstalledApp, key: &str, val: RegValue) {
    let non_empty = |s: String| (!s.trim().is_empty()).then_some(s);
    match (key.to_ascii_lowercase().as_str(), val) {
        ("displayname", RegValue::Str(s)) => app.name = s,
        ("displayversion", RegValue::Str(s)) => app.version = non_empty(s),
        ("publisher", RegValue::Str(s)) => app.publisher = non_empty(s),
        ("installlocation", RegValue::Str(s)) => app.location = non_empty(s),
        ("uninstallstring", RegValue::Str(s)) => app.uninstall_string = non_empty(s),
        ("quietuninstallstring", RegValue::Str(s)) => app.quiet_uninstall_string = non_empty(s),
        ("parentkeyname", RegValue::Str(s)) => app.parent_key = non_empty(s),
        ("windowsinstaller", RegValue::Dword(n)) => app.windows_installer = n == 1,
        ("systemcomponent", RegValue::Dword(n)) => app.system_component = n == 1,
        ("noremove", RegValue::Dword(n)) => app.no_remove = n == 1,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SYSTEM_REG: &str = r#"WINE REGISTRY Version 2

[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\FabFilter Total Bundle_is1] 1796095592
#time=1dd8143c30b5d80
"DisplayName"="FabFilter Total Bundle"
"DisplayVersion"="2026.10"
"Publisher"="FabFilter & Team V.R"
"InstallLocation"="C:\\Program Files\\FabFilter\\"
"QuietUninstallString"="\"C:\\Program Files\\FabFilter\\unins000.exe\" /SILENT"
"UninstallString"="\"C:\\Program Files\\FabFilter\\unins000.exe\""

[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{43B0D101-A022-48F4-9D04-BA404CEB1D53}] 1793593858
"DisplayName"="Microsoft Visual C++ 2022 X64 Minimum Runtime - 14.44.35211"
"DisplayVersion"="14.44.35211"
"SystemComponent"=dword:00000001
"UninstallString"=str(2):"MsiExec.exe /I{43B0D101-A022-48F4-9D04-BA404CEB1D53}"
"WindowsInstaller"=dword:00000001

[Software\\Wow6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\FabFilter Pro-DS 1.32] 1796063707
"DisplayName"="FabFilter Pro-DS 1.32"
"UninstallString"="C:\\Program Files\\FabFilter\\Pro-DS\\Uninst.exe"

[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\FabFilter Total Bundle_is1\\SubKey] 1796095592
"DisplayName"="Should be ignored"
"#;

    #[test]
    fn parses_64_and_32_bit_entries_and_filters_system_components() {
        let all = parse_reg(SAMPLE_SYSTEM_REG, Scope::System, Scope::System32);
        assert_eq!(all.len(), 3, "subkey must be ignored: {all:?}");

        let visible: Vec<_> = all.iter().filter(|a| a.is_user_facing()).collect();
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].name, "FabFilter Total Bundle");
        assert_eq!(visible[0].version.as_deref(), Some("2026.10"));
        assert_eq!(visible[0].scope, Scope::System);
        assert_eq!(visible[1].name, "FabFilter Pro-DS 1.32");
        assert_eq!(visible[1].scope, Scope::System32);

        let hidden = &all[1];
        assert!(hidden.system_component);
        assert!(hidden.windows_installer);
        assert!(!hidden.is_user_facing());
        assert_eq!(
            hidden.uninstall_string.as_deref(),
            Some("MsiExec.exe /I{43B0D101-A022-48F4-9D04-BA404CEB1D53}")
        );
    }

    #[test]
    fn parses_hex_utf16le_continued_values() {
        // "App" in UTF-16LE with NUL terminator across two lines.
        let reg = concat!(
            "WINE REGISTRY Version 2\n\n",
            "[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\HexApp] 1\n",
            "\"DisplayName\"=hex(1):41,00,\\\n  70,00,70,00,00,00\n",
            "\"UninstallString\"=\"C:\\\\uninst.exe\"\n",
        );
        let apps = parse_reg(reg, Scope::User, Scope::User);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "App");
    }

    #[test]
    fn parses_quoted_and_unquoted_uninstall_commands_and_msi() {
        assert_eq!(
            build_plan(
                r#""C:\Program Files\FabFilter\unins000.exe" /SILENT"#,
                false,
                true
            ),
            Some(UninstallPlan::Direct {
                program: r"C:\Program Files\FabFilter\unins000.exe".into(),
                args: vec!["/SILENT".into()],
            })
        );
        assert_eq!(
            build_plan(
                r"C:\Program Files\FabFilter\Pro-DS\Uninst.exe",
                false,
                false
            ),
            Some(UninstallPlan::Direct {
                program: r"C:\Program Files\FabFilter\Pro-DS\Uninst.exe".into(),
                args: Vec::new(),
            })
        );
        assert_eq!(
            build_plan(r"C:\Program Files\App\uninst.exe /S", false, false),
            Some(UninstallPlan::Direct {
                program: r"C:\Program Files\App\uninst.exe".into(),
                args: vec!["/S".into()],
            })
        );
        assert_eq!(
            build_plan("MsiExec.exe /I{1234}", true, false),
            Some(UninstallPlan::Direct {
                program: "MsiExec.exe".into(),
                args: vec!["/X{1234}".into()],
            })
        );
        assert_eq!(
            build_plan("MsiExec.exe /I{1234}", true, true),
            Some(UninstallPlan::Direct {
                program: "MsiExec.exe".into(),
                args: vec!["/X{1234}".into(), "/qn".into()],
            })
        );
        assert_eq!(
            build_plan(r"%LocalAppData%\App\uninst.exe /S", false, false),
            Some(UninstallPlan::Shell {
                line: r"%LocalAppData%\App\uninst.exe /S".into(),
            })
        );
    }

    #[test]
    fn resolve_matches_exact_then_unique_partial_and_refuses_ambiguous() {
        let apps = parse_reg(SAMPLE_SYSTEM_REG, Scope::System, Scope::System32);
        let visible: Vec<_> = apps.into_iter().filter(|a| a.is_user_facing()).collect();

        assert_eq!(
            resolve("games", &visible, "fabfilter pro-ds 1.32")
                .unwrap()
                .name,
            "FabFilter Pro-DS 1.32"
        );
        assert_eq!(
            resolve("games", &visible, "Pro-DS").unwrap().name,
            "FabFilter Pro-DS 1.32"
        );
        assert!(matches!(
            resolve("games", &visible, "FabFilter"),
            Err(Error::MultipleApps { .. })
        ));
        assert!(matches!(
            resolve("games", &visible, "Missing"),
            Err(Error::NoSuchApp { .. })
        ));
    }

    #[test]
    fn remove_section_deletes_only_the_target_uninstall_key() {
        let updated = remove_section(
            SAMPLE_SYSTEM_REG,
            r"Software\\Wow6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\FabFilter Pro-DS 1.32",
        );
        assert!(!updated.contains("FabFilter Pro-DS 1.32"));
        assert!(updated.contains("FabFilter Total Bundle"));
        assert!(updated.contains("{43B0D101-A022-48F4-9D04-BA404CEB1D53}"));
    }
}
