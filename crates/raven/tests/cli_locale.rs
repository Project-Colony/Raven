//! The command line speaks the language the locale names, and only that one.
//!
//! Run as a user would run it, with nothing in the environment but the
//! locale, so the test covers how the language is chosen as well as the words.

use std::process::{Command, Output};

fn raven(locale: &[(&str, &str)], args: &[&str]) -> Output {
    let home = std::env::temp_dir().join(format!(
        "raven-locale-{}-{}",
        std::process::id(),
        args.join("_")
    ));
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(args)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .envs(locale.iter().copied())
        .output()
        .expect("raven starts");
    let _ = std::fs::remove_dir_all(&home);
    out
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn help_is_french_under_a_french_locale() {
    let help = stdout(&raven(&[("LANG", "fr_FR.UTF-8")], &["--help"]));
    assert!(
        help.contains("Exécuter des programmes Windows sous Linux"),
        "{help}"
    );
    assert!(help.contains("Utilisation :"), "{help}");
    assert!(help.contains("Commandes:"), "{help}");
    assert!(help.contains("Afficher l'aide"), "{help}");

    let start = stdout(&raven(
        &[("LC_MESSAGES", "fr_CA")],
        &["env", "start", "--help"],
    ));
    assert!(
        start.contains("Le montage coûte 0,04 s"),
        "the long help is French too: {start}"
    );

    let detach = stdout(&raven(&[("LANG", "fr")], &["env", "detach", "-h"]));
    assert!(detach.contains("[par défaut : d]"), "{detach}");
    assert!(!detach.contains("[default"), "{detach}");
}

#[test]
fn help_is_english_under_the_c_locale() {
    let help = stdout(&raven(&[("LC_ALL", "C")], &["--help"]));
    assert!(
        help.contains("Run Windows programs on Linux against a real Windows installation"),
        "{help}"
    );
    assert!(help.contains("Usage:"), "{help}");
    assert!(help.contains("Commands:"), "{help}");
}

#[test]
fn lc_all_outranks_lang_the_way_posix_orders_them() {
    let help = stdout(&raven(
        &[("LC_ALL", "C"), ("LANG", "fr_FR.UTF-8")],
        &["--help"],
    ));
    assert!(help.contains("Usage:"), "LC_ALL=C must win: {help}");
}

#[test]
fn a_library_error_reaches_the_terminal_in_french() {
    let out = raven(&[("LANG", "fr_FR.UTF-8")], &["env", "status", "nowhere"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with("Erreur : aucun environnement nommé \"nowhere\""),
        "{err}"
    );
}

#[test]
fn env_open_resolves_default_and_speaks_the_locale() {
    let home = std::env::temp_dir().join(format!("raven-open-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let upper = home.join(".local/share/Colony/Raven/environments/games/upper");
    std::fs::create_dir_all(&upper).unwrap();
    std::fs::write(
        home.join(".local/share/Colony/Raven/environments/games/environment.toml"),
        "base = \"win11\"\n",
    )
    .unwrap();
    // A stand-in opener that records what it was asked to open.
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        bin.join("xdg-open"),
        "#!/bin/sh\nprintf '%s' \"$1\" > \"$HOME/opened\"\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(bin.join("xdg-open"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let raven = |args: &[&str], lang: &str| {
        Command::new(env!("CARGO_BIN_EXE_raven"))
            .args(args)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", &path)
            .env("LANG", lang)
            .output()
            .expect("raven starts")
    };

    // Without a name, a default or a running session, it fails in the
    // caller's locale.
    let none = raven(&["env", "open", "--path"], "fr_FR.UTF-8");
    assert_eq!(none.status.code(), Some(1));
    let err = String::from_utf8_lossy(&none.stderr);
    assert!(
        err.contains("aucun par défaut"),
        "expected French error, got: {err}"
    );

    // With a default, `--path` prints upper/, and without it the opener gets it.
    let config_dir = home.join(".config/Colony/Raven");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("default-environment"), "games").unwrap();
    let out = raven(&["env", "open", "--path"], "C");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out).trim(), upper.to_string_lossy());

    let opened = raven(&["env", "open"], "C");
    assert!(opened.status.success(), "{opened:?}");
    assert_eq!(
        std::fs::read_to_string(home.join("opened")).unwrap(),
        upper.to_string_lossy()
    );
    assert!(
        stdout(&opened).contains("C:\\Games\\Game.exe"),
        "{opened:?}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn env_apps_and_uninstall_read_prefix_registry_and_report_errors() {
    let home = std::env::temp_dir().join(format!("raven-apps-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let env_dir = home.join(".local/share/Colony/Raven/environments/games");
    let prefix = env_dir.join("prefix");
    std::fs::create_dir_all(&prefix).unwrap();
    std::fs::write(env_dir.join("environment.toml"), "base = \"win11\"\n").unwrap();
    let config_dir = home.join(".config/Colony/Raven");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("default-environment"), "games").unwrap();

    // No apps yet: localized empty message.
    let empty = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["env", "apps"])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "fr_FR.UTF-8")
        .output()
        .expect("raven starts");
    assert!(empty.status.success());
    assert!(
        stdout(&empty).contains("Aucune application installée"),
        "{}",
        stdout(&empty)
    );

    // Populate system.reg and user.reg with user-facing and system-component apps.
    std::fs::write(
        prefix.join("system.reg"),
        concat!(
            "WINE REGISTRY Version 2\n\n",
            "[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\MyApp] 1\n",
            "\"DisplayName\"=\"My Cool App\"\n",
            "\"DisplayVersion\"=\"1.2.0\"\n",
            "\"UninstallString\"=\"C:\\\\Program Files\\\\MyApp\\\\uninst.exe\"\n\n",
            "[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\Hidden] 1\n",
            "\"DisplayName\"=\"Hidden Runtime\"\n",
            "\"SystemComponent\"=dword:00000001\n",
            "\"UninstallString\"=\"MsiExec.exe /I{1111}\"\n",
        ),
    )
    .unwrap();
    std::fs::write(
        prefix.join("user.reg"),
        concat!(
            "WINE REGISTRY Version 2\n\n",
            "[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\UserTool] 1\n",
            "\"DisplayName\"=\"User Tool\"\n",
            "\"DisplayVersion\"=\"0.9\"\n",
            "\"UninstallString\"=\"\\\"C:\\\\users\\\\u\\\\AppData\\\\Local\\\\UserTool\\\\uninstall.exe\\\"\"\n",
        ),
    )
    .unwrap();

    let listed = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["env", "apps"])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("raven starts");
    assert!(listed.status.success());
    let listed_out = stdout(&listed);
    assert!(listed_out.contains("My Cool App"), "{listed_out}");
    assert!(listed_out.contains("1.2.0"), "{listed_out}");
    assert!(listed_out.contains("User Tool"), "{listed_out}");
    assert!(!listed_out.contains("Hidden Runtime"), "{listed_out}");

    let all_out = stdout(
        &Command::new(env!("CARGO_BIN_EXE_raven"))
            .args(["env", "apps", "--all"])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("raven starts"),
    );
    assert!(all_out.contains("Hidden Runtime"), "{all_out}");

    // Uninstalling an app whose uninstaller .exe is missing reports cleanly.
    let missing_exe = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["env", "uninstall", "Cool App"])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("raven starts");
    assert_eq!(missing_exe.status.code(), Some(1));
    let err = String::from_utf8_lossy(&missing_exe.stderr);
    assert!(
        err.contains("the uninstaller for \"My Cool App\" is missing")
            && err.contains("--remove-entry"),
        "unexpected stderr: {err}"
    );

    // Removing the stale registry entry removes it from `raven env apps`.
    let removed = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["env", "uninstall", "Cool App", "--remove-entry"])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("raven starts");
    assert!(removed.status.success(), "{:?}", removed);
    let after = stdout(
        &Command::new(env!("CARGO_BIN_EXE_raven"))
            .args(["env", "apps"])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("raven starts"),
    );
    assert!(!after.contains("My Cool App"), "{after}");
    assert!(after.contains("User Tool"), "{after}");

    let _ = std::fs::remove_dir_all(&home);
}
