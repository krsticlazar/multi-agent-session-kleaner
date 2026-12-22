use crate::{
    model::{Origin, Root, RootKind},
    store::{self, Env},
};

/// The Claude home first, then its temp folder.
// shortcut: managed settings are not read; read them if Claude Code users on managed PCs report
// sessions in a folder that is not listed.
pub fn roots(env: Env) -> Vec<Root> {
    let home = store::home_root(env, RootKind::ClaudeHome, "CLAUDE_CONFIG_DIR", ".claude");
    let settings = home
        .ready()
        .and_then(|folder| store::read_settings(folder, "settings.json").ok())
        .map(Option::unwrap_or_default);
    // The `env` block of the settings can move both folders. Its values are not parsed: a mention
    // is enough to stop trusting the environment.
    let mentions = |names: &[&str]| {
        settings.as_ref().is_none_or(|text| {
            let text = text.to_uppercase();
            names
                .iter()
                .any(|name| text.contains(&format!("\"{name}\"")))
        })
    };

    let temp = if mentions(&["CLAUDE_CODE_TMPDIR", "TEMP", "TMP"]) {
        store::unknown(
            RootKind::ClaudeTemp,
            Origin::ProviderSettings,
            "settings.json may set another temp folder or cannot be read",
        )
    } else {
        temp_root(env)
    };
    let mut roots = vec![home, temp];
    if settings.is_some() && mentions(&["CLAUDE_CONFIG_DIR"]) {
        roots.push(store::unknown(
            RootKind::ClaudeHome,
            Origin::ProviderSettings,
            "settings.json sets another Claude folder",
        ));
    }
    roots
}

/// Claude Code may have run with another environment, so `Origin::Default` is only a candidate.
// shortcut: Windows folder name only; add `claude-<uid>` if MASKL supports other systems.
fn temp_root(env: Env) -> Root {
    let configured = store::var(env, "CLAUDE_CODE_TMPDIR").map(|path| (Origin::Environment, path));
    let system = || {
        let path = store::var(env, "TEMP").or_else(|| store::var(env, "TMP"))?;
        Some((Origin::Default, path))
    };
    match configured.or_else(system) {
        Some((origin, path)) => store::root(RootKind::ClaudeTemp, origin, path.join("claude")),
        None => store::unknown(
            RootKind::ClaudeTemp,
            Origin::Default,
            "the temp folder is not set",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::RootState, store::tests::env};
    use std::{fs, path::Path};

    fn found(kind: RootKind, origin: Origin, state: RootState) -> Root {
        Root {
            kind,
            origin,
            state,
        }
    }

    #[test]
    fn default_roots() {
        let temp = tempfile::tempdir().unwrap();
        let [home, tmp] = [".claude", "claude"].map(|name| temp.path().join(name));
        fs::create_dir(&home).unwrap();
        let env = env(&[
            ("USERPROFILE", temp.path()),
            ("HOME", temp.path()),
            ("TEMP", temp.path()),
        ]);
        assert_eq!(
            roots(&env),
            [
                found(
                    RootKind::ClaudeHome,
                    Origin::Default,
                    RootState::Ready(home)
                ),
                found(
                    RootKind::ClaudeTemp,
                    Origin::Default,
                    RootState::Missing(tmp)
                ),
            ]
        );
    }

    #[test]
    fn custom_roots() {
        let temp = tempfile::tempdir().unwrap();
        let [home, base] = ["home", "tmp"].map(|name| temp.path().join(name));
        fs::create_dir(&home).unwrap();
        fs::create_dir_all(base.join("claude")).unwrap();
        fs::write(home.join("settings.json"), r#"{"env":{"OTHER":"x"}}"#).unwrap();
        let env = env(&[
            ("USERPROFILE", Path::new("unused")),
            ("CLAUDE_CONFIG_DIR", &home),
            ("CLAUDE_CODE_TMPDIR", &base),
            ("TEMP", temp.path()),
        ]);
        assert_eq!(
            roots(&env),
            [
                found(
                    RootKind::ClaudeHome,
                    Origin::Environment,
                    RootState::Ready(home)
                ),
                found(
                    RootKind::ClaudeTemp,
                    Origin::Environment,
                    RootState::Ready(base.join("claude"))
                ),
            ]
        );
    }

    #[test]
    fn unknown_roots_are_reported_instead_of_guessed() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let unknown = |root: &Root| matches!(root.state, RootState::Unknown(_));
        let custom = env(&[("CLAUDE_CONFIG_DIR", &home), ("TEMP", temp.path())]);

        let missing = roots(&custom);
        assert_eq!(missing[0].state, RootState::Missing(home.clone()));
        assert!(unknown(&missing[1]));

        fs::create_dir(&home).unwrap();
        assert!(!unknown(&roots(&custom)[1]));
        let no_temp = env(&[("CLAUDE_CONFIG_DIR", &home)]);
        assert!(unknown(&roots(&no_temp)[1]));

        let settings = home.join("settings.json");
        fs::write(&settings, r#"{"env":{"CLAUDE_CODE_TMPDIR":"D:\\t"}}"#).unwrap();
        assert!(unknown(&roots(&custom)[1]));
        fs::write(&settings, b"\xff").unwrap();
        assert!(unknown(&roots(&custom)[1]));

        fs::write(&settings, r#"{"env":{"CLAUDE_CONFIG_DIR":"D:\\c"}}"#).unwrap();
        let moved = roots(&custom);
        assert_eq!(moved.len(), 3);
        assert_eq!(moved[2].kind, RootKind::ClaudeHome);
        assert!(!unknown(&moved[0]) && !unknown(&moved[1]) && unknown(&moved[2]));

        assert!(roots(&env(&[])).iter().all(unknown));
    }
}
