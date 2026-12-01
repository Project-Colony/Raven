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
