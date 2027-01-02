//! Per-check compiler answers. The holder owns all entries. Linux abstract
//! sockets leave no file on exit or crash. A lost message costs a probe.
//!
//! The socket name is public. Authenticate each request with the hold
//! nonce, never sending the nonce or the environment over the socket.
//! A connected datagram client accepts replies only from its peer.

use crate::Nonce;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::net::Shutdown;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{env, fs, io};

const LIMIT: usize = 8192;
const HEADER: usize = 64; // BLAKE3 tag followed by the query key.
const PACKET: usize = HEADER + LIMIT + 1; // Detect a truncated datagram.
const TIMEOUT: Duration = Duration::from_millis(50);
type Key = [u8; 32];

fn address(nonce: &Nonce) -> Option<SocketAddr> {
    SocketAddr::from_abstract_name(format!("brokkr-info-v1-{}", nonce.auth_hash().as_str())).ok()
}

fn secret(nonce: &Nonce) -> Key {
    blake3::derive_key("brokkr compiler query v1", nonce.expose().as_bytes())
}

/// Drop before releasing the hold, including on a failed check.
pub struct Answers(UnixDatagram, Option<JoinHandle<()>>);

impl Answers {
    pub fn start(nonce: &Nonce) -> Option<Self> {
        let socket = UnixDatagram::bind_addr(&address(nonce)?).ok()?;
        socket.set_write_timeout(Some(TIMEOUT)).ok()?;
        let server = socket.try_clone().ok()?;
        let secret = secret(nonce);
        let worker = thread::Builder::new()
            .name("rustc-info".into())
            .spawn(move || serve(&server, &secret))
            .ok()?;
        Some(Self(socket, Some(worker)))
    }
}

impl Drop for Answers {
    fn drop(&mut self) {
        // Shutdown wakes recv_from with an unnamed peer on Linux.
        if self.0.shutdown(Shutdown::Read).is_ok()
            && let Some(worker) = self.1.take()
        {
            worker.join().ok();
        }
    }
}

fn authenticated<'a>(packet: &'a [u8], secret: &Key) -> Option<(&'a Key, &'a [u8])> {
    if packet.len() >= PACKET {
        return None;
    }
    let (tag, body) = packet.split_first_chunk::<32>()?;
    if blake3::keyed_hash(secret, body).as_bytes() != tag {
        return None;
    }
    body.split_first_chunk::<32>()
}

fn serve(socket: &UnixDatagram, secret: &Key) {
    let mut answers = HashMap::<Key, Vec<u8>>::new();
    let mut packet = [0; PACKET];
    while let Ok((n, peer)) = socket.recv_from(&mut packet) {
        if peer.is_unnamed() {
            break;
        }
        let Some((key, value)) = authenticated(&packet[..n], secret) else {
            continue;
        };
        if value.is_empty() {
            let reply = answers.get(key).map_or(&[][..], Vec::as_slice);
            socket.send_to_addr(reply, &peer).ok();
        } else if answers.len() < 512 {
            answers.insert(*key, packet[..n].to_vec());
        }
    }
}

/// A miss retains the connected socket for publishing a success.
struct Client {
    socket: UnixDatagram,
    secret: Key,
    key: Key,
}

impl Client {
    fn connect(nonce: &Nonce) -> Option<Self> {
        let local = SocketAddr::from_abstract_name(crate::identity_bytes().ok()?).ok()?;
        let socket = UnixDatagram::bind_addr(&local).ok()?;
        socket.set_read_timeout(Some(TIMEOUT)).ok()?;
        socket.set_write_timeout(Some(TIMEOUT)).ok()?;
        socket.connect_addr(&address(nonce)?).ok()?;
        Some(Self {
            socket,
            secret: secret(nonce),
            key: [0; 32],
        })
    }

    fn lookup(&self) -> Option<Vec<u8>> {
        self.send(&[])?;
        let mut data = [0; PACKET];
        let n = self.socket.recv(&mut data).ok()?;
        if n == 0 {
            return Some(Vec::new());
        }
        let (key, value) = authenticated(&data[..n], &self.secret)?;
        (*key == self.key).then(|| value.to_vec())
    }

    fn send(&self, data: &[u8]) -> Option<()> {
        let mut packet = vec![0; 32];
        packet.extend(self.key);
        packet.extend(data);
        let tag = blake3::keyed_hash(&self.secret, &packet[32..]);
        packet[..32].copy_from_slice(tag.as_bytes());
        self.socket.send(&packet).ok()?;
        Some(())
    }
}

/// Only for the fixed, stdin-free probes admitted by the callers. Neither
/// caller changes the command's inherited environment or directory. Resolve
/// the toolchain again after a miss, before publishing a clean success.
pub fn probe(
    cmd: &mut Command,
    resolve: impl Fn() -> Option<(PathBuf, Option<PathBuf>)>,
) -> Option<io::Result<Output>> {
    if cmd.get_current_dir().is_some() || cmd.get_envs().next().is_some() {
        return None;
    }
    let nonce = Nonce::parse(&env::var(brokkr_child_env::CAPABILITY_ENV).ok()?)?;
    let mut client = Client::connect(&nonce)?;
    let key = |cmd: &Command| fingerprint(cmd, &resolve()?);
    client.key = key(cmd)?;
    let data = client.lookup()?;
    if !data.is_empty() {
        return Some(Ok(Output {
            status: ExitStatus::from_raw(0),
            stdout: data,
            stderr: Vec::new(),
        }));
    }
    let result = cmd.output();
    if let Ok(output) = &result
        && reusable(output)
        && key(cmd) == Some(client.key)
    {
        client.send(&output.stdout);
    }
    Some(result)
}

fn reusable(output: &Output) -> bool {
    output.status.success()
        && output.stderr.is_empty()
        && (1..=LIMIT).contains(&output.stdout.len())
}

fn stamp(h: &mut blake3::Hasher, path: &Path) -> Option<()> {
    let m = path.symlink_metadata().ok()?;
    if !m.is_file() && !m.is_dir() {
        return None;
    }
    h.update(path.as_os_str().as_encoded_bytes()).update(&[0]);
    for v in [
        m.dev(),
        m.ino(),
        m.len(),
        m.ctime().cast_unsigned(),
        m.ctime_nsec().cast_unsigned(),
    ] {
        h.update(&v.to_ne_bytes());
    }
    Some(())
}

fn fingerprint(cmd: &Command, (compiler, proxy): &(PathBuf, Option<PathBuf>)) -> Option<Key> {
    let home = env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|d| d.join(".rustup")))?;
    inputs(
        cmd,
        env::vars_os().collect(),
        &env::current_dir().ok()?,
        &home,
        compiler,
        proxy.as_deref(),
    )
}

fn inputs(
    cmd: &Command,
    mut vars: Vec<(OsString, OsString)>,
    cwd: &Path,
    home: &Path,
    compiler: &Path,
    proxy: Option<&Path>,
) -> Option<Key> {
    let mut h = blake3::Hasher::new();
    for arg in std::iter::once(cmd.get_program()).chain(cmd.get_args()) {
        h.update(arg.as_encoded_bytes()).update(&[0]);
    }
    h.update(&[0]);
    vars.sort();
    for (name, value) in vars {
        // This launch's observation label changes on every spawn. The
        // admitted rustc queries cannot expand env! or run a wrapper.
        if name == brokkr_child_env::EXEC_ENV {
            continue;
        }
        if name.as_encoded_bytes().starts_with(b"LD_") {
            return None;
        }
        h.update(name.as_encoded_bytes())
            .update(b"=")
            .update(value.as_encoded_bytes())
            .update(&[0]);
    }
    h.update(&[0]);
    stamp(&mut h, cwd)?;
    if let Some(proxy) = proxy {
        stamp(&mut h, proxy)?;
    }
    let root = compiler.parent()?.parent()?;
    if root.parent()? != home.join("toolchains")
        || compiler != root.join("bin/rustc")
        || compiler.canonicalize().ok()? != compiler
    {
        return None;
    }
    // Limit reuse to rustup distributions. Linked toolchains, scripts and
    // paths through a symlink can select another compiler on every call.
    let name = root.file_name()?.to_str()?;
    let arch = name
        .strip_suffix("-unknown-linux-gnu")?
        .rsplit('-')
        .next()?;
    stamp(
        &mut h,
        &root.join(format!(
            "lib/rustlib/manifest-rustc-{arch}-unknown-linux-gnu"
        )),
    )?;
    stamp(&mut h, root)?;
    stamp(&mut h, compiler)?;
    // A manifest can survive replacement of bin/rustc by a wrapper.
    // Require the ELF header and the Rust driver name in the prefix
    // where distribution binaries have their dynamic string table.
    let mut magic = [0; 8192];
    fs::File::open(compiler).ok()?.read_exact(&mut magic).ok()?;
    if !magic.starts_with(b"\x7fELF")
        || !magic
            .windows(b"librustc_driver".len())
            .any(|w| w == b"librustc_driver")
    {
        return None;
    }
    let lib = root.join("lib");
    stamp(&mut h, &lib)?;
    for file in fs::read_dir(lib).ok()? {
        let file = file.ok()?;
        if file.file_name().as_encoded_bytes().starts_with(b"lib") {
            stamp(&mut h, &file.path())?;
        }
    }
    Some(*h.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    brokkr_test_scratch::declare!(pub(crate) SCRATCH, root = "../..");

    #[test]
    fn reuse_tracks_lane_toolchain_and_directory() -> io::Result<()> {
        let home = SCRATCH.dir("queries", "inputs").canonicalize()?;
        let root = home.join("toolchains/stable-x86_64-unknown-linux-gnu");
        let compiler = root.join("bin/rustc");
        let driver = root.join("lib/librustc_driver.so");
        fs::create_dir_all(root.join("bin"))?;
        fs::create_dir_all(root.join("lib/rustlib"))?;
        fs::write(
            root.join("lib/rustlib/manifest-rustc-x86_64-unknown-linux-gnu"),
            "file:bin/rustc",
        )?;
        let mut image = b"\x7fELFlibrustc_driver".to_vec();
        image.resize(8192, 0);
        fs::write(&compiler, &image)?;
        fs::write(&driver, "one")?;
        let key = |arg: &str, lane: &str, dir: &Path| {
            inputs(
                Command::new(&compiler).arg(arg),
                vec![("LANE".into(), lane.into())],
                dir,
                &home,
                &compiler,
                None,
            )
        };
        let current = || key("-vV", "a", &home);
        let first = current();
        assert!(first.is_some());
        assert_ne!(first, key("--version", "a", &home));
        assert_ne!(first, key("-vV", "b", &home));
        assert_ne!(first, key("-vV", "a", &root));
        fs::write(driver, "another")?;
        let second = current();
        assert!(second.is_some());
        assert_ne!(first, second);
        image.push(0);
        fs::write(&compiler, image)?;
        assert_ne!(second, current());
        fs::write(&compiler, "#!/bin/sh")?;
        assert!(current().is_none());
        Ok(())
    }

    #[test]
    fn only_clean_successes_can_be_published() {
        let mut output = Output {
            status: ExitStatus::from_raw(0),
            stdout: b"answer".to_vec(),
            stderr: Vec::new(),
        };
        assert!(reusable(&output));
        output.stderr.push(1);
        assert!(!reusable(&output));
        output.stderr.clear();
        output.status = ExitStatus::from_raw(1 << 8);
        assert!(!reusable(&output));
    }

    #[test]
    fn answers_are_private_to_one_live_check() {
        let nonce = Nonce::mint().expect("nonce");
        let answers = Answers::start(&nonce).expect("bind");
        let mut client = Client::connect(&nonce).expect("connect");
        assert_eq!(client.lookup(), Some(vec![]));
        client.send(b"answer").expect("publish");
        assert_eq!(client.lookup().as_deref(), Some(b"answer".as_slice()));
        client.key[0] = 1;
        assert_eq!(client.lookup(), Some(vec![]));
        let other = Nonce::mint().expect("nonce");
        assert!(Client::connect(&other).is_none());
        drop(answers);
        assert!(Client::connect(&nonce).is_none());
        let _next = Answers::start(&nonce).expect("rebind");
        assert_eq!(
            Client::connect(&nonce).expect("connect").lookup(),
            Some(vec![])
        );
    }
}
