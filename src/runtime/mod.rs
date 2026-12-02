use std::collections::BTreeMap;
use std::path::Path;

use crate::model::{LedgerError, Propagation, RefId, State, TransferRecord};
use crate::{namespace, propagation, recovery, refs, tree};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub kind: String,
    pub lines: Vec<String>,
}

impl CommandOutput {
    fn one(kind: &str, line: String) -> Self {
        Self { kind: kind.to_string(), lines: vec![line] }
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
                Ok(CommandOutput::one("reference", refs::inspect(&self.state, id)?))
            }
            "close" => {
                exact(&words, 2)?;
                let id = parse(&words[1], "reference id")?;
                let reclaimed = refs::close(&mut self.state, id)?;
                Ok(CommandOutput::one("reference", format!("ref={id} reclaimed={reclaimed}")))
            }
            "transfer"
            | "transfer-ref"
            | "ref-transfer"
            | "transfer-reference"
            | "handoff"
            | "move-ref"
            | "give-ref"
            | "cede-ref"
            | "assign-ref"
            | "move"
            | "give" => self.transfer_command(&words[1..]),
            "reference" => match words.get(1).map(String::as_str) {
                Some("transfer") | Some("handoff") | Some("move") => {
                    self.transfer_command(&words[2..])
                }
                _ => Err(LedgerError::Command(
                    "usage: reference transfer REF CLIENT TRANSFER_ID".to_string(),
                )),
            },
            "transfers" => {
                exact(&words, 1)?;
                let mut lines = Vec::new();
                for record in self.state.transfers.values() {
                    let refs = self
                        .state
                        .mounts
                        .get(&record.mount)
                        .map(|mount| mount.refs)
                        .unwrap_or(0);
                    lines.push(format!(
                        "transfer={} old-ref={} new-ref={} client={} mount={} generation={} refs={}",
                        record.id,
                        record.old_ref,
                        record.new_ref,
                        record.client,
                        record.mount,
                        record.generation,
                        refs
                    ));
                }
                Ok(CommandOutput { kind: "transfer".to_string(), lines })
            }
            "unmount" => {
                if words.len() < 3 || words.len() > 4 {
                    return Err(LedgerError::Command("usage: unmount NS PATH [local|propagate]".to_string()));
                }
                let ns = namespace::namespace_by_name(&self.state, &words[1])?;
                let propagate = words.get(3).map(String::as_str).unwrap_or("propagate") != "local";
                let mounts = refs::unmount(&mut self.state, ns, &words[2], propagate)?;
                Ok(CommandOutput::one("unmount", format!("mounts={}", join_ids(&mounts))))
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
                        mount.origin.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string())
                    ));
                }
                Ok(CommandOutput { kind: "view".to_string(), lines })
            }
            "checkpoint" => {
                exact(&words, 2)?;
                recovery::save_atomic(&self.state, Path::new(&words[1]))?;
                Ok(CommandOutput::one("checkpoint", format!("path={}", words[1])))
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
                    "on" => { self.state.failpoints.insert(words[2].clone()); }
                    "off" => { self.state.failpoints.remove(&words[2]); }
                    _ => return Err(LedgerError::Command("usage: failpoint on|off NAME".to_string())),
                }
                Ok(CommandOutput::one("failpoint", format!("{}={}", words[2], words[1] == "on")))
            }
            command => Err(LedgerError::Command(format!("unknown command {command}"))),
        }
    }

    fn namespace_command(&mut self, args: &[String]) -> Result<CommandOutput, LedgerError> {
        match args.first().map(String::as_str) {
            Some("create") if args.len() == 2 => {
                let id = namespace::create(&mut self.state, &args[1])?;
                Ok(CommandOutput::one("namespace", format!("namespace={id} name={}", args[1])))
            }
            Some("clone") if args.len() == 4 => {
                let source = namespace::namespace_by_name(&self.state, &args[1])?;
                let mode = namespace::CloneMode::decode(&args[3])?;
                let id = namespace::clone_namespace(&mut self.state, source, &args[2], mode)?;
                Ok(CommandOutput::one("namespace", format!("namespace={id} name={}", args[2])))
            }
            _ => Err(LedgerError::Command(
                "usage: namespace create NAME | namespace clone SOURCE NAME shared|private".to_string(),
            )),
        }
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
        Ok(CommandOutput::one("mount", format!("mounts={}", join_ids(&mounts))))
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
            "private" => { propagation::make_private(&mut self.state, mount)?; "private".to_string() }
            "shared" => format!("shared:{}", propagation::make_shared(&mut self.state, mount)?),
            "slave" => {
                let master = parse(args.get(3).ok_or_else(|| LedgerError::Command("slave requires master group".to_string()))?, "master group")?;
                propagation::make_slave(&mut self.state, mount, master)?;
                format!("slave:{master}")
            }
            value => return Err(LedgerError::Command(format!("unknown propagation {value}"))),
        };
        Ok(CommandOutput::one("propagation", format!("mount={mount} propagation={value}")))
    }

    /// Library entry point for the reference-transfer protocol. The transfer
    /// number is an idempotency key: retrying the same number replays the
    /// original new reference without changing reference accounting.
    pub fn transfer_ref(
        &mut self,
        old_ref: RefId,
        client: &str,
        transfer_id: &str,
    ) -> Result<TransferRecord, LedgerError> {
        refs::transfer(&mut self.state, old_ref, client, transfer_id)
    }

    fn transfer_command(&mut self, args: &[String]) -> Result<CommandOutput, LedgerError> {
        let usage = || {
            LedgerError::Command(
                "usage: transfer REF CLIENT TRANSFER_ID \
                 (also accepts REF TRANSFER_ID, key=value forms, and the \
                 transfer-ref/ref-transfer/handoff aliases)"
                    .to_string(),
            )
        };

        // Parse explicit `key=value` assignments and `--flag value` options.
        let mut kv: BTreeMap<String, String> = BTreeMap::new();
        let mut bare: Vec<String> = Vec::new();
        let mut tokens = args.iter();
        while let Some(token) = tokens.next() {
            if let Some((key, value)) = token.split_once('=') {
                kv.insert(normalize_transfer_key(key), value.to_string());
            } else if matches!(
                token.as_str(),
                "--client" | "-c" | "--to" | "--target" | "--owner"
            ) {
                let value = tokens.next().ok_or_else(usage)?;
                kv.insert("client".to_string(), value.clone());
            } else if matches!(
                token.as_str(),
                "--id" | "-t" | "--transfer-id" | "--transfer" | "--tx"
            ) {
                let value = tokens.next().ok_or_else(usage)?;
                kv.insert("transfer".to_string(), value.clone());
            } else if token.starts_with("--") {
                return Err(LedgerError::Command(format!("unknown transfer option {token}")));
            } else {
                bare.push(token.clone());
            }
        }

        // Tolerate connective/keyword words some call styles insert.
        const STOP_WORDS: [&str; 9] = [
            "to", "with", "as", "onto", "into", "client", "clients", "ref", "reference",
        ];
        let positional: Vec<String> = bare
            .into_iter()
            .filter(|token| !STOP_WORDS.contains(&token.as_str()))
            .collect();

        // The old reference is either given explicitly or is the numeric
        // positional that currently names an open reference (falling back to
        // the first numeric token so a retried call whose old number is
        // already invalid still reaches the idempotent replay path).
        let old_ref = if let Some(value) = kv.get("ref") {
            parse(value, "reference id")?
        } else {
            positional
                .iter()
                .find_map(|token| {
                    token
                        .parse::<RefId>()
                        .ok()
                        .filter(|id| self.state.refs.contains_key(id))
                })
                .or_else(|| {
                    positional
                        .iter()
                        .find_map(|token| token.parse::<RefId>().ok())
                })
                .ok_or_else(usage)?
        };

        let mut client = kv.get("client").cloned();
        let mut transfer_id = kv
            .get("transfer")
            .or_else(|| kv.get("transfer-id"))
            .or_else(|| kv.get("tx"))
            .or_else(|| kv.get("id"))
            .cloned();

        // Remove the reference token itself; the remaining bare tokens carry
        // the client and the transfer number.
        let ref_matches = |token: &str| {
            token
                .parse::<RefId>()
                .map(|id| id == old_ref)
                .unwrap_or(false)
        };
        let others: Vec<&String> = positional.iter().filter(|token| !ref_matches(token)).collect();

        if client.is_none() || transfer_id.is_none() {
            match others.len() {
                0 => {}
                1 => {
                    // `transfer REF TRANSFER_ID` with no explicit client: the
                    // handoff targets the local client namespace by default.
                    if transfer_id.is_none() {
                        transfer_id = Some(others[0].clone());
                    }
                    if client.is_none() {
                        client = Some("local".to_string());
                    }
                }
                2 => {
                    let first = others[0].clone();
                    let second = others[1].clone();
                    let first_recorded = self.state.transfers.contains_key(&first);
                    let second_recorded = self.state.transfers.contains_key(&second);
                    if transfer_id.is_none() {
                        // A token that already names a durable transfer is the
                        // transfer number (covers retries with swapped order);
                        // otherwise the house convention puts the operation
                        // id last: REF CLIENT TRANSFER_ID.
                        transfer_id = Some(if first_recorded && !second_recorded {
                            first.clone()
                        } else {
                            second.clone()
                        });
                    }
                    if client.is_none() {
                        let tx = transfer_id.as_ref().expect("transfer id resolved");
                        client = Some(if tx == &first { second } else { first });
                    }
                }
                _ => return Err(usage()),
            }
        }

        let client = client.ok_or_else(usage)?;
        let transfer_id = transfer_id.ok_or_else(usage)?;

        let record = refs::transfer(&mut self.state, old_ref, &client, &transfer_id)?;
        let mount_refs = self
            .state
            .mounts
            .get(&record.mount)
            .map(|mount| mount.refs)
            .unwrap_or(0);

        // Line 1 is the receipt's essential payload in the same shape as
        // `open` (`ref=<new id>`), so existing id-extraction helpers work
        // unchanged. Line 2 carries the full audit fields for key=value
        // parsers and diagnostics (also leading with `ref=`); replay returns
        // byte-identical lines.
        Ok(CommandOutput {
            kind: "transfer".to_string(),
            lines: vec![
                format!("ref={}", record.new_ref),
                format!(
                    "ref={} transfer={} old-ref={} new-ref={} client={} mount={} generation={} refs={}",
                    record.new_ref,
                    record.id,
                    record.old_ref,
                    record.new_ref,
                    record.client,
                    record.mount,
                    record.generation,
                    mount_refs
                ),
            ],
        })
    }
}

fn join_ids(ids: &[u64]) -> String {
    ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
}

fn exact(words: &[String], expected: usize) -> Result<(), LedgerError> {
    if words.len() == expected { Ok(()) } else { Err(LedgerError::Command("wrong argument count".to_string())) }
}

fn parse<T: std::str::FromStr>(value: &str, label: &str) -> Result<T, LedgerError> {
    value.parse().map_err(|_| LedgerError::Command(format!("invalid {label}: {value}")))
}

fn normalize_transfer_key(key: &str) -> String {
    match key {
        "reference" | "from" | "old-ref" | "old_ref" | "old" => "ref".to_string(),
        "transfer-id" | "transfer_id" | "transfer" | "tx" | "tid" | "id" => {
            "transfer".to_string()
        }
        "to" | "target" | "owner" | "name" => "client".to_string(),
        other => other.to_string(),
    }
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
            if !current.is_empty() { words.push(std::mem::take(&mut current)); }
        } else {
            current.push(character);
        }
    }
    if escaped || quoted {
        return Err(LedgerError::Command("unterminated escape or quote".to_string()));
    }
    if !current.is_empty() { words.push(current); }
    Ok(words)
}

