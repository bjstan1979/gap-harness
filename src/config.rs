//! Shared parsing primitives. Each domain owns its fallback and validation policy.
use std::path::PathBuf;

pub(crate) fn trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

pub(crate) fn positive(value: Option<&str>) -> Option<usize> {
    trimmed(value)?.parse().ok().filter(|&n| n > 0)
}

#[derive(Clone, Copy)]
pub(crate) struct ConfigFile {
    pub key: &'static str,
    name: &'static str,
}

impl ConfigFile {
    pub const AUTH: Self = Self {
        key: "GAP_AUTH_PATH",
        name: "auth.json",
    };
    pub const PROVIDERS: Self = Self {
        key: "GAP_PROVIDERS_PATH",
        name: "providers.json",
    };
    pub const PROFILE: Self = Self {
        key: "GAP_USER_PROFILE_PATH",
        name: "user.md",
    };
    pub const CONNECTIONS: Self = Self {
        key: "GAP_CONNECTIONS_PATH",
        name: "connections.json",
    };
    pub const TOOLS: Self = Self {
        key: "GAP_TOOLS_JSON_PATH",
        name: "tools.json",
    };

    pub fn path(self) -> Option<PathBuf> {
        self.resolve(
            std::env::var(self.key).ok().as_deref(),
            crate::agent::home_dir,
        )
    }

    fn resolve(
        self,
        value: Option<&str>,
        home: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        trimmed(value)
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".gap-harness").join(self.name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_keep_relative_overrides_and_defer_home_lookup() {
        for (file, name) in [
            (ConfigFile::AUTH, "auth.json"),
            (ConfigFile::PROVIDERS, "providers.json"),
            (ConfigFile::PROFILE, "user.md"),
            (ConfigFile::CONNECTIONS, "connections.json"),
            (ConfigFile::TOOLS, "tools.json"),
        ] {
            assert_eq!(
                file.resolve(Some(" local path "), || panic!()),
                Some("local path".into())
            );
            assert_eq!(
                file.resolve(Some("  "), || Some("home".into())),
                Some(PathBuf::from("home").join(".gap-harness").join(name))
            );
            assert_eq!(file.resolve(None, || None), None);
        }
    }

    #[test]
    fn positive_numbers_ignore_zero_invalid_and_overflow() {
        for value in ["", "0", "-1", "1.5", "18446744073709551616"] {
            assert_eq!(positive(Some(value)), None);
        }
        assert_eq!(positive(Some(" 42 ")), Some(42));
    }
}
