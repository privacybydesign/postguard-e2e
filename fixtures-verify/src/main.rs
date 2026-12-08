//! Opens every container in the committed corpus (`../fixtures`) with the
//! CURRENT working-tree `pg-core` — the archival half of the read-forever
//! guarantee (EPIC issue #206, corpus in #19/#23).
//!
//! The containers were sealed by *published* writers (`@e4a/pg-wasm` via the
//! live stack, published `pg-core` releases via `../fixtures/gen*`); this binary
//! unseals them with the `pg-core` checked out next to this repo. If it fails,
//! the working tree broke wire-format compatibility (VERSION constant, bincode
//! framing, header layout, …) and ciphertexts in the wild — old encrypted
//! emails and files — would fail identically. That must be a deliberate,
//! versioned decision, never an accident.
//!
//! Usage:
//!
//! ```text
//! cargo run                                  # driver: every set, every container
//! cargo run -- --case <set-dir> <container>  # one container, in this process
//! ```
//!
//! Some containers in the corpus are **expected to fail**: their header
//! signature block was replaced by one another signing key made over the same
//! header bytes. The current `pg-core` has to reject every one of them, and
//! [`check_tampered`] says what "reject" is allowed to mean — an error alone is
//! not enough, because a container that is merely broken raises the same one.
//!
//! The driver runs each container in a **child process**, which is not
//! tidiness. A reader handed a container whose header layout it no longer
//! agrees with does not always return an error: it can read a garbage length
//! prefix and abort on the allocation (`memory allocation of N bytes failed`,
//! SIGABRT). An abort is not a panic, so `catch_unwind` cannot hold it, and in
//! one process the first such container would take every remaining one with it.
//! Per-container children also mean the failure line names the container that
//! died and the signal that killed it, instead of pointing at whatever ran
//! next.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use pg_core::api::Parameters;
use pg_core::artifacts::{UserSecretKey, VerifyingKey};
use pg_core::client::rust::stream::UnsealerStreamConfig;
use pg_core::client::rust::UnsealerMemoryConfig;
use pg_core::client::{Unsealer, VerificationResult};
use pg_core::identity::Policy;
use pg_core::kem::cgw_kv::CGWKV;

use serde::Deserialize;

/// `meta.json` layouts this verifier understands. A schema it does not
/// recognise is a failure and never a skip: a corpus job that reads nothing and
/// reports success is worse than no job at all.
///
/// 3 has the same layout as 2; the bump marks the sets sealed from `pg-core`
/// 0.6.4 on, so a later field can be added to 3 and a verifier that only knows
/// 1 and 2 refuses those sets instead of reading past the field.
const SUPPORTED_SCHEMA_VERSIONS: &[u32] = &[1, 2, 3];

/// The attribute type every set's sender identity is expressed in.
const SENDER_ATTR_TYPE: &str = "pbdf.sidn-pbdf.email.email";

/// Directories under `fixtures/` that are tooling rather than a fixture set.
/// One generator crate per pinned writer — see `../fixtures/gen-0-6-4/Cargo.toml`.
const NOT_A_SET: &[&str] = &["node_modules", "gen", "gen-0-6-4"];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    /// Absent in the original hand-generated set, which predates the field.
    #[serde(default = "schema_v1")]
    schema_version: u32,
    sealed_by: String,
    recipient_id: String,
    sender_email: String,
    /// Set-wide plaintext (schema 1). Schemas 2 and 3 record one per container.
    #[serde(default)]
    plaintext_b64: Option<String>,
    #[serde(default)]
    containers: Option<Vec<Container>>,
    /// The claims a `*-privsig` container signs its payload with.
    #[serde(default)]
    sender_private: Option<Attr>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Container {
    file: String,
    mode: String,
    #[serde(default)]
    private_signing: bool,
    #[serde(default)]
    plaintext_b64: Option<String>,
    /// Present on a container the corpus expects a reader to reject. Schema 3
    /// was bumped so a field could be added to it; this is that field.
    #[serde(default)]
    tampered: Option<Tamper>,
}

/// What was done to a tampered container. `meta.json` says what the container
/// *is* and never what a reader must do about it — the file is frozen forever,
/// and every reader older than postguard#347 opens these and recovers the
/// plaintext. What the *current* `pg-core` must do about it is this binary's
/// business, and it is not negotiable: reject.
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Tamper {
    kind: String,
    /// The container this one is byte-for-byte identical to outside its header
    /// signature block. Every assertion below is made against it.
    swapped_from: String,
    /// The sender address the replacement block claims.
    attacker_email: String,
}

#[derive(Deserialize)]
struct Attr {
    t: String,
    v: String,
}

#[derive(Deserialize)]
struct UskResponse {
    key: UserSecretKey<CGWKV>,
}

fn schema_v1() -> u32 {
    1
}

impl Meta {
    fn parse(dir: &Path) -> Result<Meta, String> {
        let raw = fs::read(dir.join("meta.json")).map_err(|e| format!("read meta.json: {e}"))?;
        let meta: Meta =
            serde_json::from_slice(&raw).map_err(|e| format!("parse meta.json: {e}"))?;
        if !SUPPORTED_SCHEMA_VERSIONS.contains(&meta.schema_version) {
            return Err(format!(
                "meta.json schemaVersion {} is newer than this verifier understands (knows {:?}) \
                 — teach it the new layout rather than skipping the set",
                meta.schema_version, SUPPORTED_SCHEMA_VERSIONS
            ));
        }
        Ok(meta)
    }

    /// The containers to open. Schema 1 has no list: it is exactly the two
    /// classic files, public signature only. Spelling that default out here is
    /// what lets the corpus stay append-only — the original set's `meta.json`
    /// can never be edited to add the field.
    fn containers(&self) -> Vec<Container> {
        self.containers.clone().unwrap_or_else(|| {
            ["mem.bin", "stream.bin"]
                .into_iter()
                .zip(["memory", "stream"])
                .map(|(file, mode)| Container {
                    file: file.to_string(),
                    mode: mode.to_string(),
                    private_signing: false,
                    plaintext_b64: None,
                    tampered: None,
                })
                .collect()
        })
    }

    fn plaintext(&self, container: &Container) -> Result<Vec<u8>, String> {
        let b64 = container
            .plaintext_b64
            .as_ref()
            .or(self.plaintext_b64.as_ref())
            .ok_or_else(|| {
                format!(
                    "{}: no plaintextB64 on the container and none set-wide — \
                     nothing to compare the decrypted bytes against",
                    container.file
                )
            })?;
        base64_decode(b64).map_err(|e| format!("{}: plaintextB64: {e}", container.file))
    }
}

/// The two PKG artifacts every set commits, which is everything needed to open
/// its containers.
struct Keys {
    vk: VerifyingKey,
    usk: UserSecretKey<CGWKV>,
}

impl Keys {
    fn read(dir: &Path) -> Result<Keys, String> {
        let read = |name: &str| fs::read(dir.join(name)).map_err(|e| format!("read {name}: {e}"));
        let vk: Parameters<VerifyingKey> =
            serde_json::from_slice(&read("vk.json")?).map_err(|e| format!("parse vk.json: {e}"))?;
        let usk: UskResponse = serde_json::from_slice(&read("usk.json")?)
            .map_err(|e| format!("parse usk.json: {e}"))?;
        Ok(Keys {
            vk: vk.public_key,
            usk: usk.key,
        })
    }
}

/// Parses the header and reads the recipients it lists and the sender identity
/// it *claims*, without decrypting: `Unsealer::unseal` consumes the unsealer,
/// so `claimed_sender` has to be read from one of its own.
fn inspect(ct: &[u8], mode: &str, vk: &VerifyingKey) -> Result<(Vec<String>, Policy), String> {
    match mode {
        "memory" => {
            let unsealer = Unsealer::<Vec<u8>, UnsealerMemoryConfig>::new(ct, vk)
                .map_err(|e| format!("parse header: {e:?}"))?;
            Ok((
                unsealer.header.recipients.keys().cloned().collect(),
                unsealer.claimed_sender,
            ))
        }
        "stream" => futures::executor::block_on(async {
            let mut reader = futures::io::Cursor::new(ct);
            let unsealer = Unsealer::<_, UnsealerStreamConfig>::new(&mut reader, vk)
                .await
                .map_err(|e| format!("parse header: {e:?}"))?;
            Ok((
                unsealer.header.recipients.keys().cloned().collect(),
                unsealer.claimed_sender,
            ))
        }),
        other => Err(format!("unknown container mode {other}")),
    }
}

/// Decrypts and verifies one container. The `unseal:` prefix is load-bearing:
/// [`check_tampered`] uses it to tell a rejection at the payload from one at
/// the header.
fn unseal(
    ct: &[u8],
    mode: &str,
    ident: &str,
    keys: &Keys,
) -> Result<(Vec<u8>, VerificationResult), String> {
    match mode {
        "memory" => {
            let unsealer = Unsealer::<Vec<u8>, UnsealerMemoryConfig>::new(ct, &keys.vk)
                .map_err(|e| format!("parse header: {e:?}"))?;
            unsealer
                .unseal(ident, &keys.usk)
                .map_err(|e| format!("unseal: {e:?}"))
        }
        "stream" => {
            let mut reader = futures::io::Cursor::new(ct);
            let mut plain = Vec::new();
            let verified = futures::executor::block_on(async {
                let unsealer = Unsealer::<_, UnsealerStreamConfig>::new(&mut reader, &keys.vk)
                    .await
                    .map_err(|e| format!("parse header: {e:?}"))?;
                unsealer
                    .unseal(ident, &keys.usk, &mut plain)
                    .await
                    .map_err(|e| format!("unseal: {e:?}"))
            })?;
            Ok((plain, verified))
        }
        other => Err(format!("unknown container mode {other}")),
    }
}

/// Opens one container and checks everything the corpus promises about it —
/// or, for a tampered one, that it is refused. See [`check_positive`] and
/// [`check_tampered`].
fn open_case(dir: &Path, file: &str) -> Result<(), String> {
    let meta = Meta::parse(dir)?;
    let container = meta
        .containers()
        .into_iter()
        .find(|c| c.file == file)
        .ok_or_else(|| format!("meta.json declares no container {file}"))?;
    let keys = Keys::read(dir)?;

    match container.tampered.clone() {
        None => check_positive(dir, &meta, &container, &keys),
        Some(tamper) => check_tampered(dir, &meta, &container, &tamper, &keys),
    }
}

/// The recovered plaintext, the verified public sender policy, and whether a
/// private signing policy is present exactly when the container was sealed with
/// one.
fn check_positive(
    dir: &Path,
    meta: &Meta,
    container: &Container,
    keys: &Keys,
) -> Result<(), String> {
    let ct =
        fs::read(dir.join(&container.file)).map_err(|e| format!("read {}: {e}", container.file))?;
    let want = meta.plaintext(container)?;
    let (plain, verified) = unseal(&ct, &container.mode, &meta.recipient_id, keys)?;

    if plain != want {
        return Err(format!(
            "plaintext mismatch: recovered {} bytes, expected {}",
            plain.len(),
            want.len()
        ));
    }
    check_signatures(&verified, meta, container)
}

/// A container whose header signature block was replaced. Four things are
/// asserted together, because `Error::IncorrectSignature` is what plain
/// corruption raises too — postguard#347 reuses it deliberately, a new variant
/// on a public enum with no `#[non_exhaustive]` being a major — so "it returned
/// an error" would pass just as happily on a fixture that is merely broken:
///
/// 1. the good twin still opens, plaintext and sender verified;
/// 2. the tampered container's header still parses, and lists the same
///    recipients as the twin;
/// 3. `claimed_sender` — what the container claims before anything is
///    decrypted — is the swapped-in sender and not the real one;
/// 4. only `unseal` fails.
fn check_tampered(
    dir: &Path,
    meta: &Meta,
    container: &Container,
    tamper: &Tamper,
    keys: &Keys,
) -> Result<(), String> {
    let twin = meta
        .containers()
        .into_iter()
        .find(|c| c.file == tamper.swapped_from)
        .ok_or_else(|| {
            format!(
                "meta.json declares no container {}, so there is nothing to compare this tamper \
                 against",
                tamper.swapped_from
            )
        })?;
    check_positive(dir, meta, &twin, keys)
        .map_err(|e| format!("the good twin {} must still open: {e}", twin.file))?;

    let twin_ct = fs::read(dir.join(&twin.file)).map_err(|e| format!("read {}: {e}", twin.file))?;
    let (twin_recipients, _) = inspect(&twin_ct, &twin.mode, &keys.vk)?;

    let ct =
        fs::read(dir.join(&container.file)).map_err(|e| format!("read {}: {e}", container.file))?;
    let (recipients, claimed) = inspect(&ct, &container.mode, &keys.vk)
        .map_err(|e| format!("the tampered container's header must still parse: {e}"))?;

    if recipients != twin_recipients {
        return Err(format!(
            "header recipients {recipients:?} differ from the twin {}'s {twin_recipients:?} — \
             the tamper is supposed to leave the header alone",
            twin.file
        ));
    }
    if !has_attribute(&claimed, SENDER_ATTR_TYPE, &tamper.attacker_email) {
        return Err(format!(
            "the header should already claim {}: {:?}",
            tamper.attacker_email, claimed.con
        ));
    }
    if has_attribute(&claimed, SENDER_ATTR_TYPE, &meta.sender_email) {
        return Err(format!(
            "the header still claims the real sender {} — this container is not the tamper \
             meta.json says it is",
            meta.sender_email
        ));
    }

    match unseal(&ct, &container.mode, &meta.recipient_id, keys) {
        Err(e) if e.starts_with("unseal:") => Ok(()),
        Err(e) => Err(format!(
            "expected the tampered container to be rejected while unsealing, and the header \
             parsed a moment ago, but: {e}"
        )),
        Ok((plain, verified)) => Err(format!(
            "the current pg-core opened a {} container and reported {:?} as its VERIFIED sender \
             over {} recovered bytes — a swapped header signature block is being handed to a \
             user as authentic (postguard#347)",
            tamper.kind,
            verified.public.con,
            plain.len()
        )),
    }
}

fn check_signatures(
    verified: &VerificationResult,
    meta: &Meta,
    container: &Container,
) -> Result<(), String> {
    if !has_attribute(&verified.public, SENDER_ATTR_TYPE, &meta.sender_email) {
        return Err(format!(
            "verified public sender policy does not carry email={}: {:?}",
            meta.sender_email, verified.public.con
        ));
    }

    match (container.private_signing, &verified.private) {
        (false, Some(private)) => Err(format!(
            "container is not privately signed but the reader reported a private policy: {:?}",
            private.con
        )),
        (true, None) => Err(
            "container is privately signed but the reader reported no private policy".to_string(),
        ),
        (true, Some(private)) => {
            let want = meta.sender_private.as_ref().ok_or_else(|| {
                "meta.json declares a privately signed container but no senderPrivate to check it \
                 against"
                    .to_string()
            })?;
            if !has_attribute(private, &want.t, &want.v) {
                return Err(format!(
                    "verified private sender policy does not carry {}={}: {:?}",
                    want.t, want.v, private.con
                ));
            }
            Ok(())
        }
        (false, None) => Ok(()),
    }
}

fn has_attribute(policy: &Policy, atype: &str, value: &str) -> bool {
    policy
        .con
        .iter()
        .any(|a| a.atype == atype && a.value.as_deref() == Some(value))
}

/// Runs one container in a child process and turns its fate into a message.
/// A signal is reported as a signal, because that is what a shifted header
/// looks like from out here and the number is the only clue the child got no
/// chance to print.
fn run_case(exe: &Path, dir: &Path, file: &str) -> Result<(), String> {
    let out = Command::new(exe)
        .arg("--case")
        .arg(dir)
        .arg(file)
        .output()
        .map_err(|e| format!("spawn {}: {e}", exe.display()))?;

    if out.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        out.status.signal()
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;

    Err(match signal {
        // A reader that aborts rather than returning an error is the expected
        // shape of a header-layout break, so say so here: without this line the
        // only evidence is an exit code and a reader that printed nothing.
        Some(sig) => {
            format!(
            "reader died on signal {sig} before it could report — a published-writer container \
             whose header the current pg-core no longer agrees with aborts on a garbage length \
             prefix rather than returning an error{}",
            if stderr.is_empty() { String::new() } else { format!(": {stderr}") }
        )
        }
        None if stderr.is_empty() => format!("exited with {}", out.status),
        None => stderr,
    })
}

/// Returns the number of sets read, containers opened, and tampered containers
/// refused. The two container counts are kept apart because a run that opened
/// everything would be a *failure* of the second kind.
fn drive(fixtures: &Path) -> Result<(usize, usize, usize), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut dirs: Vec<PathBuf> = fs::read_dir(fixtures)
        .map_err(|e| format!("cannot read {}: {e}", fixtures.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter(|p| {
            !p.file_name()
                .is_some_and(|n| NOT_A_SET.iter().any(|s| n == *s))
        })
        .collect();
    dirs.sort();

    let mut sets = 0;
    let mut opened = 0;
    let mut refused = 0;
    let mut failures = Vec::new();

    for dir in &dirs {
        let name = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let meta = match Meta::parse(dir) {
            Ok(meta) => meta,
            Err(e) => {
                failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        let declared = meta.containers();
        if declared.is_empty() {
            failures.push(format!("{name}: meta.json declares no containers"));
            continue;
        }
        for container in &declared {
            match run_case(&exe, dir, &container.file) {
                Ok(()) => match &container.tampered {
                    None => {
                        println!("ok    {name}/{} ({})", container.file, container.mode);
                        opened += 1;
                    }
                    Some(tamper) => {
                        println!(
                            "ok    {name}/{} ({}, {}) refused",
                            container.file, container.mode, tamper.kind
                        );
                        refused += 1;
                    }
                },
                Err(e) => failures.push(format!("{name}/{}: {e}", container.file)),
            }
        }
        println!(
            "      {name}: {} container(s), sealed by {}",
            declared.len(),
            meta.sealed_by
        );
        sets += 1;
    }

    if !failures.is_empty() {
        for failure in &failures {
            eprintln!("FAIL  {failure}");
        }
        return Err(format!(
            "{} case(s) failed: a container the corpus says must open no longer does, or one it \
             says must be refused was accepted",
            failures.len()
        ));
    }
    Ok((sets, opened, refused))
}

/// Minimal std-only base64 (standard alphabet, padded) so the verifier adds no
/// extra dependency for one field.
fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut buf: u32 = 0;
    let mut bits = 0;
    for &c in s.as_bytes() {
        if c == b'=' {
            break;
        }
        let v = ALPHABET
            .iter()
            .position(|&a| a == c)
            .ok_or_else(|| format!("invalid base64 byte {c}"))? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Ok(out)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures");

    // Child mode: exactly one container, so an abort takes only this process.
    if let ["--case", dir, file] = args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        return match open_case(Path::new(dir), file) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    if !args.is_empty() {
        eprintln!("usage: fixtures-verify [--case <set-dir> <container>]");
        return ExitCode::FAILURE;
    }

    match drive(&fixtures) {
        Ok((0, _, _)) | Ok((_, 0, _)) => {
            eprintln!(
                "no fixture sets found in {} — that itself is a failure",
                fixtures.display()
            );
            ExitCode::FAILURE
        }
        Ok((sets, opened, refused)) => {
            println!(
                "\nOK: across {sets} fixture set(s), {opened} container(s) still open with the \
                 current pg-core and {refused} tampered one(s) are refused"
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("\nwire-format compatibility check FAILED: {e}");
            ExitCode::FAILURE
        }
    }
}
