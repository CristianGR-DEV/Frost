//! Exact, case-sensitive metadata matching. These hints never authorize capture.
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rule {
    #[default]
    Manual,
    Executable,
    Class,
}
impl Rule {
    pub const ALL: [Self; 3] = [Self::Manual, Self::Executable, Self::Class];
}
impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Manual => "Manual",
            Self::Executable => "Ejecutable",
            Self::Class => "WM_CLASS",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Global,
    Match(usize),
    Ambiguous,
}

/// Only call after a user-initiated countdown on a still-valid target.
/// Never resolve or open a user-provided path. Path > file name > WM_CLASS.
/// Ties at the best rank must not select an arbitrary application profile.
pub fn choose<'a>(
    rules: impl IntoIterator<Item = (usize, Rule, &'a str)>,
    exe: Option<&Path>,
    class: Option<&str>,
) -> Choice {
    let mut best = 0;
    let mut answer = Choice::Global;
    let exe = exe.filter(|path| path.is_absolute());
    for (index, rule, key) in rules {
        if index < 2 || key.trim().is_empty() || key.contains(char::is_control) {
            continue;
        }
        let rank = match rule {
            Rule::Executable if exe.is_some_and(|p| p.as_os_str() == key) => 3,
            Rule::Executable
                if !key.contains('/')
                    && exe.and_then(Path::file_name).is_some_and(|s| s == key) =>
            {
                2
            }
            Rule::Class if class == Some(key) => 1,
            _ => continue,
        };
        if rank > best {
            best = rank;
            answer = Choice::Match(index);
        } else if rank == best {
            answer = Choice::Ambiguous;
        }
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::{choose, Choice::*, Rule::*};
    use std::path::Path;
    #[test]
    fn exact_path_beats_duplicate_names_and_class() {
        let exe = Some(Path::new("/opt/My Games/game"));
        let rules = [
            (2, Class, "Game"),
            (3, Executable, "game"),
            (4, Executable, "game"),
            (5, Executable, "/opt/My Games/game"),
        ];
        assert_eq!(choose(rules, exe, Some("Game")), Match(5));
        assert_eq!(choose(rules.into_iter().rev(), exe, Some("Game")), Match(5));
        assert_eq!(
            choose(rules[..3].iter().copied(), exe, Some("Game")),
            Ambiguous
        );
        assert_eq!(choose(rules, None, Some("Game")), Match(2));
    }
    #[test]
    fn no_partial_or_implicit_matches() {
        let rules = [
            (0, Class, "Game"),
            (1, Executable, "game"),
            (2, Manual, "game"),
            (3, Executable, "gam"),
            (4, Executable, "/other/game"),
            (5, Class, "game"),
            (6, Executable, "opt/game"),
            (7, Executable, "/opt//game"),
        ];
        assert_eq!(
            choose(rules, Some(Path::new("/opt/game")), Some("Game")),
            Global
        );
        assert_eq!(choose(rules, None, None), Global);
        assert_eq!(
            choose([(2, Class, "Game"), (3, Class, "Game")], None, Some("Game")),
            Ambiguous
        );
        assert_eq!(
            choose(
                [(2, Executable, "game")],
                Some(Path::new("/opt/game")),
                None
            ),
            Match(2)
        );
    }
}
