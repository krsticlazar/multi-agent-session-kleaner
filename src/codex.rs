use crate::{
    model::{Origin, Root, RootKind},
    store::{self, Env},
};
use std::path::{Path, PathBuf};

/// The Codex home first, then every folder that can hold its databases.
// shortcut: reads only `config.toml` in the home; read the other layers (profiles, managed and
// project config) if Codex users report databases in a folder that is not listed.
pub fn roots(env: Env) -> Vec<Root> {
    let home = store::home_root(env, RootKind::CodexHome, "CODEX_HOME", ".codex");
    let mut roots = Vec::new();
    if let Some(folder) = home.ready() {
        match store::read_settings(folder, "config.toml") {
            Ok(config) => {
                let config = config.unwrap_or_default();
                let configured = |key| match string_setting(&config, key) {
                    Ok(None) => None,
                    Ok(Some(value)) => Some(settings_root(env, folder, &value)),
                    Err(reason) => Some(store::unknown(
                        RootKind::CodexSqlite,
                        Origin::ProviderSettings,
                        reason,
                    )),
                };
                roots.push(
                    configured("sqlite_home")
                        .or_else(|| environment_root(env))
                        .unwrap_or_else(|| {
                            store::root(RootKind::CodexSqlite, Origin::Default, folder.into())
                        }),
                );
                // With `log_dir` set, Codex keeps the logs database there.
                roots.extend(configured("log_dir"));
            }
            Err(_) => roots.push(store::unknown(
                RootKind::CodexSqlite,
                Origin::ProviderSettings,
                "config.toml cannot be read",
            )),
        }
    } else {
        // Without a readable home its settings are unknown, and they would win.
        roots.push(store::unknown(
            RootKind::CodexSqlite,
            Origin::ProviderSettings,
            "the Codex home cannot be read",
        ));
    }
    roots.insert(0, home);
    roots
}

fn environment_root(env: Env) -> Option<Root> {
    let value = store::var(env, "CODEX_SQLITE_HOME")?;
    // Codex trims this variable.
    let path = match value.to_str().map(str::trim) {
        Some("") => return None,
        Some(text) => expand_home(env, text),
        None => value,
    };
    Some(store::root(
        RootKind::CodexSqlite,
        Origin::Environment,
        path,
    ))
}

/// Codex resolves relative paths in `config.toml` against the folder of that file.
fn settings_root(env: Env, home: &Path, value: &str) -> Root {
    store::root(
        RootKind::CodexSqlite,
        Origin::ProviderSettings,
        home.join(expand_home(env, value)),
    )
}

fn expand_home(env: Env, text: &str) -> PathBuf {
    if let Some(rest) = text.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with(['/', '\\']))
        && let Some(profile) = store::user_profile(env)
    {
        return profile.join(rest.trim_start_matches(['/', '\\']));
    }
    text.into()
}

/// Reads one top-level string from TOML without a parser. Anything that is not plainly
/// `key = "value"` before the first table is an error, never a guess.
fn string_setting(config: &str, key: &str) -> Result<Option<String>, &'static str> {
    const UNCLEAR: &str = "config.toml sets this folder in a form MASKL does not understand";
    let mut found = None;
    let mut top_level = true;
    for line in config.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        if line.contains(key) {
            if found.is_some() || !top_level {
                return Err(UNCLEAR);
            }
            let value = line
                .strip_prefix(key)
                .and_then(|rest| rest.trim_start().strip_prefix('='))
                .and_then(|value| string_value(value.trim_start()));
            found = Some(value.ok_or(UNCLEAR)?);
        }
        // After a table header or a multi-line string, a matching line may mean something else.
        if line.starts_with('[') || line.contains("\"\"\"") || line.contains("'''") {
            top_level = false;
        }
    }
    Ok(found)
}

/// A complete one-line TOML string, optionally followed by a comment.
fn string_value(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let quote = chars.next().filter(|c| matches!(c, '"' | '\''))?;
    let mut value = String::new();
    loop {
        match chars.next()? {
            c if c == quote => break,
            '\\' if quote == '"' => {
                value.push(chars.next().filter(|c| matches!(c, '\\' | '"'))?);
            }
            c => value.push(c),
        }
    }
    let rest = chars.as_str().trim_start();
    (rest.is_empty() || rest.starts_with('#')).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::RootState, store::tests::env};
    use std::fs;

    fn sqlite(kind: Origin, state: RootState) -> Root {
        Root {
            kind: RootKind::CodexSqlite,
            origin: kind,
            state,
        }
    }

    #[test]
    fn default_home_also_holds_the_databases() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir(&home).unwrap();
        let roots = roots(&env(&[
            ("USERPROFILE", temp.path()),
            ("HOME", temp.path()),
            ("CODEX_HOME", Path::new("")),
            ("CODEX_SQLITE_HOME", Path::new("  ")),
        ]));
        assert_eq!(
            roots,
            [
                Root {
                    kind: RootKind::CodexHome,
                    origin: Origin::Default,
                    state: RootState::Ready(home.clone()),
                },
                sqlite(Origin::Default, RootState::Ready(home)),
            ]
        );
    }

    #[test]
    fn custom_home_and_separate_sqlite_folder() {
        let temp = tempfile::tempdir().unwrap();
        let [home, from_env, from_config, logs] =
            ["home", "env", "config", "logs"].map(|name| temp.path().join(name));
        for folder in [&home, &from_env, &from_config] {
            fs::create_dir(folder).unwrap();
        }
        let env = env(&[
            ("USERPROFILE", temp.path()),
            ("HOME", temp.path()),
            ("CODEX_HOME", &home),
            ("CODEX_SQLITE_HOME", &from_env),
        ]);
        let found = roots(&env);
        assert_eq!(found[0].origin, Origin::Environment);
        assert_eq!(found[0].ready(), Some(home.as_path()));
        assert_eq!(
            found[1..],
            [sqlite(Origin::Environment, RootState::Ready(from_env))]
        );

        // The setting wins over the variable. The logs folder is a root of its own.
        fs::write(
            home.join("config.toml"),
            format!(
                "sqlite_home = '{}' # note\nlog_dir = \"~/logs\"\n[tui]\n",
                from_config.display()
            ),
        )
        .unwrap();
        assert_eq!(
            roots(&env)[1..],
            [
                sqlite(Origin::ProviderSettings, RootState::Ready(from_config)),
                sqlite(Origin::ProviderSettings, RootState::Missing(logs)),
            ]
        );

        fs::write(home.join("config.toml"), "sqlite_home = 'db'").unwrap();
        assert_eq!(
            roots(&env)[1..],
            [sqlite(
                Origin::ProviderSettings,
                RootState::Missing(home.join("db"))
            )]
        );
    }

    #[test]
    fn unreadable_settings_never_fall_back_to_a_default() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let env = env(&[("CODEX_HOME", &home), ("CODEX_SQLITE_HOME", temp.path())]);
        let unknown = |roots: &[Root]| matches!(roots[1].state, RootState::Unknown(_));

        let found = roots(&env);
        assert_eq!(found[0].state, RootState::Missing(home.clone()));
        assert!(unknown(&found));

        fs::create_dir(&home).unwrap();
        fs::write(home.join("config.toml"), b"\xff").unwrap();
        assert!(unknown(&roots(&env)));
        fs::write(home.join("config.toml"), "sqlite_home = 5").unwrap();
        assert!(unknown(&roots(&env)));
    }

    #[test]
    fn settings_are_read_exactly_or_refused() {
        let read = |config| string_setting(config, "sqlite_home");
        assert_eq!(read("model = 'x'\n# sqlite_home = 'a'\n[a]"), Ok(None));
        assert_eq!(
            read("a = 1\r\nsqlite_home=\"C:\\\\d b\\\\#1\" # c\r\n[a]"),
            Ok(Some("C:\\d b\\#1".into()))
        );
        assert_eq!(read("sqlite_home = 'C:\\new'"), Ok(Some("C:\\new".into())));
        for config in [
            "sqlite_home = \"C:\\new\"",
            "sqlite_home = '''C:\\a'''",
            "sqlite_home = 'a' 'b'",
            "sqlite_home = 'a",
            "\"sqlite_home\" = 'a'",
            "sqlite_home_2 = 'a'",
            "sqlite_home = 'a'\nsqlite_home = 'b'",
            "[profiles.x]\nsqlite_home = 'a'",
            "text = \"\"\"\nsqlite_home = 'a'\n\"\"\"",
        ] {
            assert!(read(config).is_err(), "{config}");
        }
    }
}
