//! Profile selection from read-only evidence, with known-binary fallback for modified data.
use super::{EngineProfile, GameRecord, Registry};
use crate::format::digest::{sha256_reader, to_hex};
use crate::host::filesystem::HostFs;
use std::{
    fmt, io,
    path::{Path, PathBuf},
};

/// Executable names the CMVS and CVNS installers place in the game root.
pub const EXECUTABLE_NAMES: [&str; 4] = ["cmvs.exe", "cmvs32.exe", "cmvs64.exe", "cvns.exe"];
const START_SCRIPTS: [&str; 3] = [
    "data/pack/start.ps3",
    "data/pack/start.ps2",
    "data/pack/start.pss",
];
const SCRIPT_ARCHIVE: &str = "data/pack/script.cpz";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEvidence {
    /// Display label, normally the path relative to the game root.
    pub path: String,
    pub sha256: [u8; 32],
}

impl FileEvidence {
    pub fn read_with_fs(
        fs: &dyn HostFs,
        path: &Path,
        label: impl Into<String>,
    ) -> io::Result<Self> {
        Ok(Self {
            path: label.into(),
            sha256: sha256_reader(fs.open_read(path)?)?,
        })
    }

    #[cfg(feature = "std-fs")]
    pub fn read(path: &Path, label: impl Into<String>) -> io::Result<Self> {
        Self::read_with_fs(&crate::host::filesystem::StdFs, path, label)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evidence {
    pub start_script: Option<FileEvidence>,
    pub script_archive: Option<FileEvidence>,
    pub executables: Vec<FileEvidence>,
}

impl Evidence {
    /// Hashes whichever known executables exist directly in `root`.
    pub fn executables_in_with_fs(fs: &dyn HostFs, root: &Path) -> io::Result<Vec<FileEvidence>> {
        EXECUTABLE_NAMES
            .iter()
            .filter(|name| fs.is_file(&root.join(name)))
            .map(|name| FileEvidence::read_with_fs(fs, &root.join(name), *name))
            .collect()
    }

    /// Hashes whichever known executables exist directly in `root`.
    #[cfg(feature = "std-fs")]
    pub fn executables_in(root: &Path) -> io::Result<Vec<FileEvidence>> {
        Self::executables_in_with_fs(&crate::host::filesystem::StdFs, root)
    }
}

/// Game files relative to the root, found by fixed names rather than by searching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameFiles {
    pub start_script: PathBuf,
    pub script_archive: PathBuf,
}

impl GameFiles {
    pub fn discover_with_fs(fs: &dyn HostFs, root: &Path) -> Result<Self, SelectionError> {
        let found: Vec<_> = START_SCRIPTS
            .iter()
            .filter(|p| fs.is_file(&root.join(p)))
            .collect();
        let start = match found.as_slice() {
            [one] => PathBuf::from(one),
            [] => return Err(SelectionError::MissingFile(START_SCRIPTS.join(" or "))),
            _ => return Err(SelectionError::AmbiguousStartScript),
        };
        if !fs.is_file(&root.join(SCRIPT_ARCHIVE)) {
            return Err(SelectionError::MissingFile(SCRIPT_ARCHIVE.into()));
        }
        Ok(Self {
            start_script: start,
            script_archive: PathBuf::from(SCRIPT_ARCHIVE),
        })
    }

    #[cfg(feature = "std-fs")]
    pub fn discover(root: &Path) -> Result<Self, SelectionError> {
        Self::discover_with_fs(&crate::host::filesystem::StdFs, root)
    }
    /// Basename recorded as the current script, as the original names it.
    pub fn start_name(&self) -> Vec<u8> {
        self.start_script
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("start.ps3")
            .as_bytes()
            .to_vec()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionBasis {
    /// Explicit profile selection; any record match is only reported.
    Explicit,
    /// Data hashes matched a record; no known executable was present.
    Data,
    /// Data hashes matched and every present executable is a binary of the profile.
    DataAndBinary,
    /// Modified data; every present executable uniquely identifies one game record.
    Binary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSelection<'a> {
    pub profile: &'a EngineProfile,
    /// The record identified by data or uniquely matching known executables.
    pub record: Option<&'a GameRecord>,
    pub basis: SelectionBasis,
    pub evidence: Vec<String>,
}

/// A selected profile together with the files it was identified from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game<'a> {
    pub files: GameFiles,
    pub selection: ProfileSelection<'a>,
}

#[derive(Debug)]
pub enum SelectionError {
    Io(io::Error),
    MissingFile(String),
    AmbiguousStartScript,
    UnknownProfile(String),
    /// Neither a start script nor a script archive was supplied.
    NoDataEvidence,
    UnknownGame(Vec<String>),
    UnknownBinary {
        game: String,
        file: String,
        sha256: [u8; 32],
    },
}

impl fmt::Display for SelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "profile evidence: {e}"),
            Self::MissingFile(name) => write!(f, "profile evidence: missing {name}"),
            Self::AmbiguousStartScript => {
                f.write_str("profile evidence: more than one of start.ps3/ps2/pss exists")
            }
            Self::UnknownProfile(id) => write!(f, "unknown engine profile {id}"),
            Self::NoDataEvidence => f.write_str(
                "no start script or script archive to identify the game; explicit profile selection required",
            ),
            Self::UnknownGame(evidence) => write!(
                f,
                "game data matches no recorded game ({}); explicit profile selection required",
                evidence.join("; ")
            ),
            Self::UnknownBinary { game, file, sha256 } => write!(
                f,
                "{file} sha256={} is not a recorded executable of {game} (unregistered patch?); explicit profile selection required",
                to_hex(sha256)
            ),
        }
    }
}

impl std::error::Error for SelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for SelectionError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn describe(kind: &str, file: &FileEvidence) -> String {
    format!("{kind} {} sha256={}", file.path, to_hex(&file.sha256))
}

impl Registry {
    pub fn select<'a>(
        &'a self,
        explicit: Option<&str>,
        evidence: &Evidence,
    ) -> Result<ProfileSelection<'a>, SelectionError> {
        let mut notes = Vec::new();
        notes.extend(evidence.start_script.iter().map(|f| describe("start", f)));
        notes.extend(
            evidence
                .script_archive
                .iter()
                .map(|f| describe("archive", f)),
        );
        notes.extend(
            evidence
                .executables
                .iter()
                .map(|f| describe("executable", f)),
        );
        let start_matches = |g: &GameRecord, file: &FileEvidence| {
            g.start_scripts
                .iter()
                .any(|known| known.sha256 == file.sha256)
        };
        let executables_match = |g: &GameRecord| {
            !evidence.executables.is_empty()
                && evidence
                    .executables
                    .iter()
                    .all(|exe| g.executables.iter().any(|known| known.sha256 == exe.sha256))
        };
        let data_matches: Vec<&GameRecord> =
            if evidence.start_script.is_none() && evidence.script_archive.is_none() {
                Vec::new()
            } else {
                self.games
                    .iter()
                    .filter(|g| {
                        evidence
                            .start_script
                            .as_ref()
                            .is_none_or(|f| start_matches(g, f))
                            && evidence
                                .script_archive
                                .as_ref()
                                .is_none_or(|f| f.sha256 == g.script_archive.sha256)
                    })
                    .collect()
            };
        let unique_data = |matches: &[&'a GameRecord]| -> Option<&'a GameRecord> {
            if matches.len() == 1 {
                Some(matches[0])
            } else if matches.len() > 1 && !evidence.executables.is_empty() {
                let mut narrowed = matches.iter().copied().filter(|g| executables_match(g));
                narrowed.next().filter(|_| narrowed.next().is_none())
            } else {
                None
            }
        };
        if let Some(selector) = explicit {
            let profile = self
                .resolve_profile(selector)
                .ok_or_else(|| SelectionError::UnknownProfile(selector.to_owned()))?;
            let matching_profile: Vec<&GameRecord> = data_matches
                .iter()
                .copied()
                .filter(|g| g.profile == profile.id)
                .collect();
            let record = unique_data(&matching_profile);
            if let Some(game) = record {
                notes.push(format!(
                    "data matches game {} ({})",
                    game.game, game.profile
                ));
            } else if let Some(game) = unique_data(&data_matches) {
                notes.push(format!(
                    "data matches game {} ({})",
                    game.game, game.profile
                ));
                notes.push("explicit profile differs; game record not applied".into());
            } else if !data_matches.is_empty() {
                notes.push("explicit profile differs; game record not applied".into());
            }
            return Ok(ProfileSelection {
                profile,
                record,
                basis: SelectionBasis::Explicit,
                evidence: notes,
            });
        }
        let data = unique_data(&data_matches);
        if let Some(game) = data {
            notes.push(format!(
                "data matches game {} ({})",
                game.game, game.profile
            ));
        }
        if evidence.start_script.is_none() && evidence.script_archive.is_none() {
            return Err(SelectionError::NoDataEvidence);
        }
        let game = match data {
            Some(game) => game,
            None => {
                let mut candidates = self.games.iter().filter(|game| executables_match(game));
                let game = candidates.next().filter(|_| candidates.next().is_none());
                let game = game.ok_or_else(|| SelectionError::UnknownGame(notes.clone()))?;
                // Modified hashes are expected; hashes belonging only to another game are not.
                let conflict = self.games.iter().any(|other| {
                    other.game != game.game
                        && (evidence.start_script.as_ref().is_some_and(|file| {
                            !start_matches(game, file) && start_matches(other, file)
                        }) || evidence.script_archive.as_ref().is_some_and(|file| {
                            game.script_archive.sha256 != file.sha256
                                && other.script_archive.sha256 == file.sha256
                        }))
                });
                if conflict {
                    return Err(SelectionError::UnknownGame(notes));
                }
                notes.push(format!(
                    "modified data; executables uniquely match game {} ({})",
                    game.game, game.profile
                ));
                game
            }
        };
        for exe in &evidence.executables {
            if !game.executables.iter().any(|e| e.sha256 == exe.sha256) {
                return Err(SelectionError::UnknownBinary {
                    game: game.game.clone(),
                    file: exe.path.clone(),
                    sha256: exe.sha256,
                });
            }
        }
        Ok(ProfileSelection {
            profile: self
                .profile(&game.profile)
                .ok_or_else(|| SelectionError::UnknownProfile(game.profile.clone()))?,
            record: Some(game),
            basis: if data.is_none() {
                SelectionBasis::Binary
            } else if evidence.executables.is_empty() {
                SelectionBasis::Data
            } else {
                SelectionBasis::DataAndBinary
            },
            evidence: notes,
        })
    }
    /// Identify a game directory using startup-script, archive, and executable hashes
    /// read through `fs`.
    pub fn identify_game_with_fs(
        &self,
        fs: &dyn HostFs,
        root: &Path,
        explicit: Option<&str>,
    ) -> Result<Game<'_>, SelectionError> {
        let files = GameFiles::discover_with_fs(fs, root)?;
        let label = |p: &Path| p.to_string_lossy().replace('\\', "/");
        let evidence = Evidence {
            start_script: Some(FileEvidence::read_with_fs(
                fs,
                &root.join(&files.start_script),
                label(&files.start_script),
            )?),
            script_archive: Some(FileEvidence::read_with_fs(
                fs,
                &root.join(&files.script_archive),
                label(&files.script_archive),
            )?),
            executables: Evidence::executables_in_with_fs(fs, root)?,
        };
        Ok(Game {
            selection: self.select(explicit, &evidence)?,
            files,
        })
    }

    /// Identify a game directory using startup-script, archive, and executable hashes.
    ///
    /// `explicit` optionally selects an engine profile by ID or registered game name.
    /// Reads files without executing or modifying them. Returns an error for missing
    /// or ambiguous files, inconsistent evidence, an unknown profile, or I/O failures.
    #[cfg(feature = "std-fs")]
    pub fn identify_game(
        &self,
        root: &Path,
        explicit: Option<&str>,
    ) -> Result<Game<'_>, SelectionError> {
        self.identify_game_with_fs(&crate::host::filesystem::StdFs, root, explicit)
    }
}

impl ProfileSelection<'_> {
    /// `#` comment lines describing the selection, for logs and replay headers.
    pub fn log_lines(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "# engine profile {} basis={:?} record={}",
            self.profile.id,
            self.basis,
            self.record.map_or("-", |r| r.game.as_str())
        )];
        lines.extend(
            self.evidence
                .iter()
                .map(|e| format!("# profile evidence: {e}")),
        );
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::SelectionError;
    use std::{error::Error, io};

    #[test]
    fn selection_error_forwards_io_source_and_uses_cli_free_messages() {
        let io_err = SelectionError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
        assert!(io_err.source().is_some());
        assert_eq!(io_err.source().unwrap().to_string(), "denied");

        let unknown = SelectionError::UnknownGame(vec!["no match".to_owned()]);
        assert!(unknown.source().is_none());
        let rendered = unknown.to_string();
        assert!(!rendered.contains("--profile"));
        assert!(!rendered.contains("cmvs-profile"));
    }
}
