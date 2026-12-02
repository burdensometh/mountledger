use std::path::Path;

use crate::model::{LedgerError, NamespaceId, Propagation, State};
use crate::{namespace, propagation, recovery, refs, tree};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub kind: String,
    pub lines: Vec<String>,
}

impl CommandOutput {
    fn one(kind: &str, line: String) -> Self {
        Self {
            kind: kind.to_string(),
            lines: vec![line],
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Ledger {
    pub state: State,
}

impl Ledger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn execute(&mut self, line: &str) -> Result<CommandOutput, LedgerError> {
        let words = tokenize(line)?;
        if words.is_empty() || words[0].starts_with('#') {
            return Ok(CommandOutput::one("noop", "ok".to_string()));
        }
        match words[0].as_str() {
            "namespace" => self.namespace_command(&words[1..]),
            "clone-mixed" | "mixed-clone" | "clone-subtrees" => {
                self.clone_mixed_command(&words[1..])
            }
            "mount" => self.mount_command(&words[1..]),
            "propagation" => self.propagation_command(&words[1..]),
            "open" => {
                exact(&words, 3)?;
                let ns = namespace::namespace_by_name(&self.state, &words[1])?;
                let id = refs::open(&mut self.state, ns, &words[2])?;
                Ok(CommandOutput::one("reference", format!("ref={id}")))
            }
            "inspect-ref" => {
                exact(&words, 2)?;
                let id = parse(&words[1], "reference id")?;
                Ok(CommandOutput::one(
                    "reference",
                    refs::inspect(&self.state, id)?,
                ))
            }
            "close" => {
                exact(&words, 2)?;
                let id = parse(&words[1], "reference id")?;
                let reclaimed = refs::close(&mut self.state, id)?;
                Ok(CommandOutput::one(
                    "reference",
                    format!("ref={id} reclaimed={reclaimed}"),
                ))
            }
            "unmount" => {
                if words.len() < 3 || words.len() > 4 {
                    return Err(LedgerError::Command(
                        "usage: unmount NS PATH [local|propagate]".to_string(),
                    ));
                }
                let ns = namespace::namespace_by_name(&self.state, &words[1])?;
                let propagate = words.get(3).map(String::as_str).unwrap_or("propagate") != "local";
                let mounts = refs::unmount(&mut self.state, ns, &words[2], propagate)?;
                Ok(CommandOutput::one(
                    "unmount",
                    format!("mounts={}", join_ids(&mounts)),
                ))
            }
            "view" => {
                exact(&words, 2)?;
                let ns = namespace::namespace_by_name(&self.state, &words[1])?;
                let mut lines = Vec::new();
                for (path, mount) in tree::namespace_view(&self.state, ns)? {
                    lines.push(format!(
                        "path={} mount={} fs={} ro={} propagation={} state={} refs={} origin={}",
                        path,
                        mount.id,
                        mount.fs_key,
                        mount.read_only,
                        mount.propagation.encode(),
                        mount.state.encode(),
                        mount.refs,
                        mount
                            .origin
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "-".to_string())
                    ));
                }
                Ok(CommandOutput {
                    kind: "view".to_string(),
                    lines,
                })
            }
            "checkpoint" => {
                exact(&words, 2)?;
                recovery::save_atomic(&self.state, Path::new(&words[1]))?;
                Ok(CommandOutput::one(
                    "checkpoint",
                    format!("path={}", words[1]),
                ))
            }
            "reopen" => {
                exact(&words, 2)?;
                self.state = recovery::load(Path::new(&words[1]))?;
                Ok(CommandOutput::one("reopen", format!("path={}", words[1])))
            }
            "validate" => {
                exact(&words, 1)?;
                recovery::validate(&self.state)?;
                Ok(CommandOutput::one("validate", "valid=true".to_string()))
            }
            "failpoint" => {
                exact(&words, 3)?;
                match words[1].as_str() {
                    "on" => {
                        self.state.failpoints.insert(words[2].clone());
                    }
                    "off" => {
                        self.state.failpoints.remove(&words[2]);
                    }
                    _ => {
                        return Err(LedgerError::Command(
                            "usage: failpoint on|off NAME".to_string(),
                        ))
                    }
                }
                Ok(CommandOutput::one(
                    "failpoint",
                    format!("{}={}", words[2], words[1] == "on"),
                ))
            }
            command => Err(LedgerError::Command(format!("unknown command {command}"))),
        }
    }

    /// Library entry point for subtree-selective mixed cloning. `source` and
    /// `name` are namespace names (as used by the line protocol); `private_paths`
    /// are source-namespace paths whose subtrees are forced private.
    pub fn clone_mixed<S>(
        &mut self,
        source: &str,
        name: &str,
        private_paths: &[S],
    ) -> Result<NamespaceId, LedgerError>
    where
        S: AsRef<str>,
    {
        let source_id = namespace::namespace_by_name(&self.state, source)?;
        namespace::clone_mixed(&mut self.state, source_id, name, private_paths)
    }

    fn clone_mixed_command(&mut self, args: &[String]) -> Result<CommandOutput, LedgerError> {
        // args: [SOURCE, NAME, PRIVATE_PATH ...] (plus optional option tokens)
        if args.len() < 2 {
            return Err(LedgerError::Command(
                "usage: clone-mixed SOURCE NAME PRIVATE_PATH [PRIVATE_PATH ...]".to_string(),
            ));
        }
        let source_name = &args[0];
        let name = &args[1];
        let private_paths = namespace::parse_private_path_tokens(&args[2..])?;
        let id = self.clone_mixed(source_name, name, &private_paths)?;
        Ok(CommandOutput::one(
            "namespace",
            format!("namespace={id} name={name}"),
        ))
    }

    fn namespace_command(&mut self, args: &[String]) -> Result<CommandOutput, LedgerError> {
        match args.first().map(String::as_str) {
            Some("create") if args.len() == 2 => {
                let id = namespace::create(&mut self.state, &args[1])?;
                Ok(CommandOutput::one("namespace", format!("namespace={id} name={}", args[1])))
            }
            Some("clone-mixed") | Some("mixed-clone") => self.clone_mixed_command(&args[1..]),
            Some("clone") => self.clone_command(&args[1..]),
            _ => Err(LedgerError::Command(
                "usage: namespace create NAME | namespace clone SOURCE NAME shared|private|mixed [PRIVATE_PATH ...] | namespace clone-mixed SOURCE NAME PRIVATE_PATH [PRIVATE_PATH ...]"
                    .to_string(),
            )),
        }
    }

    /// Parse `namespace clone SOURCE NAME ...`.
    ///
    /// Accepted shapes:
    /// - `clone SOURCE NAME shared|private` — whole-tree clone (baseline);
    /// - `clone SOURCE NAME mixed [PATH ...]` — mixed clone with explicit
    ///   private subtrees;
    /// - `clone SOURCE NAME shared PATH ...` — shared inheritance with the
    ///   listed subtrees carved out as private;
    /// - `clone SOURCE NAME PATH ...` — path list in the mode position;
    /// - `clone SOURCE NAME private PATH ...` — whole-private clone after
    ///   validating the listed paths exist.
    fn clone_command(&mut self, args: &[String]) -> Result<CommandOutput, LedgerError> {
        if args.len() < 3 {
            return Err(LedgerError::Command(
                "usage: namespace clone SOURCE NAME shared|private|mixed [PRIVATE_PATH ...]"
                    .to_string(),
            ));
        }
        let source_name = &args[0];
        let name = &args[1];
        let rest = &args[2..];

        let source_id = namespace::namespace_by_name(&self.state, source_name)?;

        // Path-list / option-led form: `clone SOURCE NAME /path [/path ...]`
        // or `clone SOURCE NAME --private /path ...`. A path token always
        // starts with '/' and therefore can never be a mode keyword.
        if rest[0].starts_with('/') || rest[0].starts_with("--") {
            let private_paths = namespace::parse_private_path_tokens(rest)?;
            let id = namespace::clone_mixed(&mut self.state, source_id, name, &private_paths)?;
            return Ok(CommandOutput::one(
                "namespace",
                format!("namespace={id} name={name}"),
            ));
        }

        // Baseline two-mode form with no extra subtree list.
        if rest.len() == 1 {
            let mode = namespace::CloneMode::decode(&rest[0])?;
            let id = namespace::clone_namespace(&mut self.state, source_id, name, mode)?;
            return Ok(CommandOutput::one(
                "namespace",
                format!("namespace={id} name={name}"),
            ));
        }

        // `clone SOURCE NAME mixed PATH...`
        if rest[0] == "mixed" {
            let private_paths = namespace::parse_private_path_tokens(&rest[1..])?;
            let id = namespace::clone_mixed(&mut self.state, source_id, name, &private_paths)?;
            return Ok(CommandOutput::one(
                "namespace",
                format!("namespace={id} name={name}"),
            ));
        }

        // `clone SOURCE NAME shared PATH...`: inherit everywhere except the
        // explicitly carved-out private subtrees.
        if rest[0] == "shared" {
            let private_paths = namespace::parse_private_path_tokens(&rest[1..])?;
            let id = namespace::clone_mixed(&mut self.state, source_id, name, &private_paths)?;
            return Ok(CommandOutput::one(
                "namespace",
                format!("namespace={id} name={name}"),
            ));
        }

        // `clone SOURCE NAME private PATH...`: the whole clone is private; the
        // extra paths are still validated so typos fail atomically.
        if rest[0] == "private" {
            let private_paths = namespace::parse_private_path_tokens(&rest[1..])?;
            for path in &private_paths {
                tree::resolve(&self.state, source_id, path)?;
            }
            let id = namespace::clone_namespace(
                &mut self.state,
                source_id,
                name,
                namespace::CloneMode::Private,
            )?;
            return Ok(CommandOutput::one(
                "namespace",
                format!("namespace={id} name={name}"),
            ));
        }

        Err(LedgerError::Command(format!(
            "unknown clone mode {}",
            rest[0]
        )))
    }

    fn mount_command(&mut self, args: &[String]) -> Result<CommandOutput, LedgerError> {
        if args.len() < 4 {
            return Err(LedgerError::Command(
                "usage: mount NS PATH FS OP [ro] [private|shared[:N]|slave:N]".to_string(),
            ));
        }
        let namespace = namespace::namespace_by_name(&self.state, &args[0])?;
        let read_only = args.iter().skip(4).any(|arg| arg == "ro");
        let propagation = args
            .iter()
            .skip(4)
            .find(|arg| *arg != "ro")
            .map(|arg| Propagation::decode(arg))
            .transpose()?
            .unwrap_or(Propagation::Private);
        let mounts = propagation::mount(
            &mut self.state,
            namespace,
            &args[1],
            &args[2],
            read_only,
            propagation,
            &args[3],
        )?;
        Ok(CommandOutput::one(
            "mount",
            format!("mounts={}", join_ids(&mounts)),
        ))
    }

    fn propagation_command(&mut self, args: &[String]) -> Result<CommandOutput, LedgerError> {
        if args.len() < 3 || args.len() > 4 {
            return Err(LedgerError::Command(
                "usage: propagation NS PATH private|shared|slave [MASTER_GROUP]".to_string(),
            ));
        }
        let namespace = namespace::namespace_by_name(&self.state, &args[0])?;
        let mount = tree::resolve(&self.state, namespace, &args[1])?;
        let value = match args[2].as_str() {
            "private" => {
                propagation::make_private(&mut self.state, mount)?;
                "private".to_string()
            }
            "shared" => format!(
                "shared:{}",
                propagation::make_shared(&mut self.state, mount)?
            ),
            "slave" => {
                let master = parse(
                    args.get(3).ok_or_else(|| {
                        LedgerError::Command("slave requires master group".to_string())
                    })?,
                    "master group",
                )?;
                propagation::make_slave(&mut self.state, mount, master)?;
                format!("slave:{master}")
            }
            value => return Err(LedgerError::Command(format!("unknown propagation {value}"))),
        };
        Ok(CommandOutput::one(
            "propagation",
            format!("mount={mount} propagation={value}"),
        ))
    }
}

fn join_ids(ids: &[u64]) -> String {
    ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
}

fn exact(words: &[String], expected: usize) -> Result<(), LedgerError> {
    if words.len() == expected {
        Ok(())
    } else {
        Err(LedgerError::Command("wrong argument count".to_string()))
    }
}

fn parse<T: std::str::FromStr>(value: &str, label: &str) -> Result<T, LedgerError> {
    value
        .parse()
        .map_err(|_| LedgerError::Command(format!("invalid {label}: {value}")))
}

fn tokenize(input: &str) -> Result<Vec<String>, LedgerError> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for character in input.chars() {
        if escaped {
            current.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if character.is_whitespace() && !quoted {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else {
            current.push(character);
        }
    }
    if escaped || quoted {
        return Err(LedgerError::Command(
            "unterminated escape or quote".to_string(),
        ));
    }
    if !current.is_empty() {
        words.push(current);
    }
    Ok(words)
}
