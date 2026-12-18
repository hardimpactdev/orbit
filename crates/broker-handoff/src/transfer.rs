//! The NATS-independent transport of a broker handoff: the encrypted archive of a stopped JetStream store and its
//! staged pull over direct WireGuard HTTPS.
//!
//! Nothing here knows the agent's `Context` or NATS, so the Gateway can run the same code in-process for a local
//! agentless Hub. The functions take paths, the operation key and plain values.
//!
//! - **Archive.** The whole stopped store is one tar stream (the `store/` folder, every file and folder with its mode
//!   and times; links of any kind are refused), sealed in 1 MiB ChaCha20-Poly1305 chunks under a key derived from the
//!   operation key and the Operation id. Each chunk's nonce holds its index and whether it is the last, so reordered,
//!   cut or appended chunks fail to open. A non-secret [`BrokerManifest`] names the sizes and SHA-256 digests of the
//!   archive and of the plain store archive, and every stream with its durable consumers.
//! - **Pull.** The source serves the archive over HTTPS on its WireGuard address to the one puller its stage names. Its
//!   certificate is made at stage and pinned by the destination's stage by SHA-256; every request carries an HMAC of
//!   the operation key over its method and path. The destination checks size and digest before it decrypts, unpacks
//!   into private staging, and checks the plain digest and the stream metadata before anything is promoted.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac as _};
use orbit_proto::hub_switch::{BrokerManifest, HANDOFF_KEY_LEN, MANIFEST_VERSION, StreamManifest};
use ring::aead;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

/// The operation key's bytes.
pub type Key = [u8; HANDOFF_KEY_LEN];

const MAGIC: &[u8; 8] = b"ORBNATS1";
/// The plain bytes of one sealed chunk.
pub const CHUNK: usize = 1 << 20;
/// The folder the archive holds the store under.
const ROOT: &str = "store";
/// The longest request or response head.
const MAX_HEAD: usize = 8 * 1024;
/// How long one request may stall.
const IO_TIMEOUT: Duration = Duration::from_secs(60);

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

fn mac(key: &[u8]) -> Hmac<Sha256> {
    <Hmac<Sha256> as hmac::Mac>::new_from_slice(key).expect("HMAC takes any key length")
}

/// A key for `purpose` derived from the operation key and the Operation.
fn derive(key: &Key, purpose: &str, operation: Uuid) -> Zeroizing<[u8; 32]> {
    let mut m = mac(key);
    m.update(b"orbit broker handoff v1\0");
    m.update(purpose.as_bytes());
    m.update(b"\0");
    m.update(operation.as_bytes());
    Zeroizing::new(m.finalize().into_bytes().into())
}

fn aad(operation: Uuid) -> [u8; 24] {
    let mut out = [0u8; 24];
    out[..8].copy_from_slice(MAGIC);
    out[8..].copy_from_slice(operation.as_bytes());
    out
}

fn nonce(index: u64, last: bool) -> aead::Nonce {
    let mut bytes = [0u8; 12];
    bytes[3] = u8::from(last);
    bytes[4..].copy_from_slice(&index.to_be_bytes());
    aead::Nonce::assume_unique_for_key(bytes)
}

fn archive_key(key: &Key, operation: Uuid) -> aead::LessSafeKey {
    let derived = derive(key, "archive", operation);
    aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::CHACHA20_POLY1305, derived.as_ref())
            .expect("a 32-byte ChaCha20-Poly1305 key"),
    )
}

/// Counts and hashes what passes through.
struct Hashing<W> {
    inner: W,
    hash: Sha256,
    len: u64,
}

impl<W> Hashing<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            len: 0,
        }
    }

    fn finish(self) -> (W, u64, String) {
        (self.inner, self.len, hex(&self.hash.finalize()))
    }
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
}

/// Seals what is written in chunks; [`Seal::finish`] seals the last one.
struct Seal<W: Write> {
    out: W,
    key: aead::LessSafeKey,
    aad: [u8; 24],
    index: u64,
    buf: Vec<u8>,
    plain: Hashing<io::Sink>,
}

impl<W: Write> Seal<W> {
    fn new(mut out: W, key: &Key, operation: Uuid) -> io::Result<Self> {
        out.write_all(MAGIC)?;
        out.write_all(operation.as_bytes())?;
        Ok(Self {
            out,
            key: archive_key(key, operation),
            aad: aad(operation),
            index: 0,
            buf: Vec::with_capacity(CHUNK + 1),
            plain: Hashing::new(io::sink()),
        })
    }

    fn seal(&mut self, len: usize, last: bool) -> io::Result<()> {
        let mut chunk: Vec<u8> = self.buf.drain(..len).collect();
        self.key
            .seal_in_place_append_tag(
                nonce(self.index, last),
                aead::Aad::from(self.aad),
                &mut chunk,
            )
            .map_err(|_| io::Error::other("seal an archive chunk"))?;
        self.index += 1;
        let len = u32::try_from(chunk.len()).expect("a chunk fits u32");
        self.out.write_all(&len.to_be_bytes())?;
        self.out.write_all(&chunk)
    }

    /// Seals the last chunk and answers the output with the plain size and SHA-256.
    fn finish(mut self) -> io::Result<(W, u64, String)> {
        let len = self.buf.len();
        self.seal(len, true)?;
        self.out.flush()?;
        let (_, plain_len, plain_sha) = self.plain.finish();
        Ok((self.out, plain_len, plain_sha))
    }
}

impl<W: Write> Write for Seal<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.plain.write_all(data)?;
        self.buf.extend_from_slice(data);
        // A full chunk is sealed only once more follows, so the last chunk is never one already written.
        while self.buf.len() > CHUNK {
            self.seal(CHUNK, false)?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Opens a sealed archive as a plain stream. Ends only after the last chunk, and refuses anything after it.
struct Open<R: Read> {
    input: R,
    key: aead::LessSafeKey,
    aad: [u8; 24],
    index: u64,
    plain: Vec<u8>,
    at: usize,
    done: bool,
    hash: Sha256,
    len: u64,
}

impl<R: Read> Open<R> {
    fn new(mut input: R, key: &Key, operation: Uuid) -> io::Result<Self> {
        let mut head = [0u8; 24];
        input.read_exact(&mut head)?;
        if head != aad(operation) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the archive belongs to another operation or is no broker archive",
            ));
        }
        Ok(Self {
            input,
            key: archive_key(key, operation),
            aad: head,
            index: 0,
            plain: Vec::new(),
            at: 0,
            done: false,
            hash: Sha256::new(),
            len: 0,
        })
    }

    fn next_chunk(&mut self) -> io::Result<()> {
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
        let mut len = [0u8; 4];
        self.input
            .read_exact(&mut len)
            .map_err(|_| invalid("the archive was cut before its last chunk"))?;
        let len = u32::from_be_bytes(len) as usize;
        if !(16..=CHUNK + 16).contains(&len) {
            return Err(invalid("an archive chunk has an impossible length"));
        }
        let mut chunk = vec![0u8; len];
        self.input
            .read_exact(&mut chunk)
            .map_err(|_| invalid("the archive was cut inside a chunk"))?;
        // The last chunk opens only with the last flag, any other only without it.
        let opened = [false, true].into_iter().find_map(|last| {
            let mut copy = chunk.clone();
            self.key
                .open_in_place(
                    nonce(self.index, last),
                    aead::Aad::from(self.aad),
                    &mut copy,
                )
                .ok()
                .map(|plain| (last, plain.len()))
                .map(|(last, n)| {
                    copy.truncate(n);
                    (last, copy)
                })
        });
        let Some((last, plain)) = opened else {
            return Err(invalid(
                "an archive chunk fails authentication: wrong key, operation or order",
            ));
        };
        self.index += 1;
        self.hash.update(&plain);
        self.len += plain.len() as u64;
        self.plain = plain;
        self.at = 0;
        if last {
            let mut rest = [0u8; 1];
            if self.input.read(&mut rest)? != 0 {
                return Err(invalid("the archive has bytes after its last chunk"));
            }
            self.done = true;
        }
        Ok(())
    }

    /// Reads to the end, which checks the last chunk, and answers the plain size and SHA-256.
    fn finish(mut self) -> io::Result<(u64, String)> {
        io::copy(&mut self, &mut io::sink())?;
        Ok((self.len, hex(&self.hash.finalize())))
    }
}

impl<R: Read> Read for Open<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at == self.plain.len() {
            if self.done {
                return Ok(0);
            }
            self.next_chunk()?;
        }
        let n = buf.len().min(self.plain.len() - self.at);
        buf[..n].copy_from_slice(&self.plain[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// Every stream of the store with its durable consumers, as nats-server lays them out:
/// `jetstream/<account>/streams/<stream>/obs/<consumer>`.
pub fn streams(store: &Path) -> io::Result<Vec<StreamManifest>> {
    fn dirs(path: &Path) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        match fs::read_dir(path) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if entry.file_type()?.is_dir() {
                        out.push(entry.file_name().to_string_lossy().into_owned());
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        out.sort();
        Ok(out)
    }
    let jetstream = store.join("jetstream");
    let mut out = Vec::new();
    for account in dirs(&jetstream)? {
        let streams = jetstream.join(&account).join("streams");
        for stream in dirs(&streams)? {
            let consumers = dirs(&streams.join(&stream).join("obs"))?;
            out.push(StreamManifest {
                account: account.clone(),
                stream,
                consumers,
            });
        }
    }
    out.sort();
    Ok(out)
}

/// Archives the whole stopped store at `store` into `archive`, sealed under `key` for `operation`, and answers its
/// manifest. The caller has made sure no broker runs on the store.
///
/// # Errors
///
/// The store cannot be read or holds a link, or the archive cannot be written.
pub fn export(
    store: &Path,
    key: &Key,
    operation: Uuid,
    server_name: Option<String>,
    archive: &Path,
) -> Result<BrokerManifest, String> {
    let streams = streams(store).map_err(|e| format!("read the store's streams: {e}"))?;
    refuse_links(store)?;
    let partial = archive.with_extension("partial");
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)
        .map_err(|e| format!("create {}: {e}", partial.display()))?;
    let written = (|| {
        let seal = Seal::new(Hashing::new(file), key, operation)?;
        let mut tar = tar::Builder::new(seal);
        tar.follow_symlinks(false);
        tar.mode(tar::HeaderMode::Complete);
        tar.append_dir_all(ROOT, store)?;
        let seal = tar.into_inner()?;
        let (hashing, store_size, store_sha256) = seal.finish()?;
        let (file, archive_size, archive_sha256) = hashing.finish();
        file.sync_all()?;
        io::Result::Ok((store_size, store_sha256, archive_size, archive_sha256))
    })();
    let (store_size, store_sha256, archive_size, archive_sha256) = match written {
        Ok(done) => done,
        Err(e) => {
            let _ = fs::remove_file(&partial);
            return Err(format!("archive the store: {e}"));
        }
    };
    fs::rename(&partial, archive).map_err(|e| format!("publish the archive: {e}"))?;
    sync_dir(archive.parent().unwrap_or(Path::new("/")))?;
    Ok(BrokerManifest {
        version: MANIFEST_VERSION,
        operation_id: operation,
        server_name,
        archive_size,
        archive_sha256,
        store_size,
        store_sha256,
        streams,
    })
}

fn refuse_links(dir: &Path) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("read {}: {e}", dir.display()))?;
        let kind = entry
            .file_type()
            .map_err(|e| format!("read {}: {e}", entry.path().display()))?;
        if kind.is_symlink() {
            return Err(format!(
                "the store holds the link {}; a broker store has none",
                entry.path().display()
            ));
        }
        if kind.is_dir() {
            refuse_links(&entry.path())?;
        }
    }
    Ok(())
}

/// Syncs a folder so the names in it survive a crash.
pub fn sync_dir(dir: &Path) -> Result<(), String> {
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("sync {}: {e}", dir.display()))
}

/// SHA-256 and size of a file.
pub fn file_digest(path: &Path) -> io::Result<(u64, String)> {
    let mut hashing = Hashing::new(io::sink());
    io::copy(&mut File::open(path)?, &mut hashing)?;
    let (_, len, sha) = hashing.finish();
    Ok((len, sha))
}

/// Opens the archive at `archive` against `manifest` into the new private folder `staging`, and answers the
/// restored store (`<staging>/store`). Checks the archive's size and digest before decrypting, every chunk while
/// decrypting, and the plain digest and the stream metadata after. On an error `staging` is removed.
///
/// # Errors
///
/// What did not match, or an I/O error.
pub fn import(
    archive: &Path,
    manifest: &BrokerManifest,
    key: &Key,
    staging: &Path,
) -> Result<PathBuf, String> {
    manifest
        .validate()
        .map_err(|e| format!("the manifest is invalid: {e}"))?;
    let (size, sha) =
        file_digest(archive).map_err(|e| format!("read {}: {e}", archive.display()))?;
    if (size, sha.as_str()) != (manifest.archive_size, manifest.archive_sha256.as_str()) {
        return Err("the archive does not match its manifest's size and SHA-256".into());
    }
    fs::create_dir(staging).map_err(|e| format!("create {}: {e}", staging.display()))?;
    let result = unpack(archive, manifest, key, staging);
    if result.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    result
}

fn unpack(
    archive: &Path,
    manifest: &BrokerManifest,
    key: &Key,
    staging: &Path,
) -> Result<PathBuf, String> {
    fs::set_permissions(staging, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("protect {}: {e}", staging.display()))?;
    let file = File::open(archive).map_err(|e| format!("open {}: {e}", archive.display()))?;
    let open = Open::new(io::BufReader::new(file), key, manifest.operation_id)
        .map_err(|e| format!("open the archive: {e}"))?;
    let mut tar = tar::Archive::new(open);
    tar.set_preserve_permissions(true);
    tar.set_preserve_mtime(true);
    tar.set_overwrite(false);
    tar.set_unpack_xattrs(false);
    for entry in tar
        .entries()
        .map_err(|e| format!("read the archive: {e}"))?
    {
        let mut entry = entry.map_err(|e| format!("read the archive: {e}"))?;
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            return Err(format!(
                "the archive holds a {kind:?} entry; a broker store has only files and folders"
            ));
        }
        let path = entry
            .path()
            .map_err(|e| format!("read the archive: {e}"))?
            .into_owned();
        if path.components().next() != Some(std::path::Component::Normal(ROOT.as_ref())) {
            return Err(format!(
                "the archive names {} outside its store",
                path.display()
            ));
        }
        if !entry
            .unpack_in(staging)
            .map_err(|e| format!("unpack {}: {e}", path.display()))?
        {
            return Err(format!(
                "the archive names {} outside staging",
                path.display()
            ));
        }
    }
    let (plain_len, plain_sha) = tar
        .into_inner()
        .finish()
        .map_err(|e| format!("read the archive: {e}"))?;
    if (plain_len, plain_sha.as_str()) != (manifest.store_size, manifest.store_sha256.as_str()) {
        return Err("the store archive does not match its manifest's size and SHA-256".into());
    }
    let store = staging.join(ROOT);
    let restored = streams(&store).map_err(|e| format!("read the restored streams: {e}"))?;
    if restored != manifest.streams {
        return Err("the restored streams and consumers differ from the manifest".into());
    }
    Ok(store)
}

/// The source's HTTPS identity for one handoff: a self-signed certificate for its WireGuard address.
#[derive(Clone, Serialize, Deserialize)]
pub struct Identity {
    certificate: String,
    key: orbit_proto::nats::Secret,
}

impl Identity {
    /// A new identity for `ip`.
    ///
    /// # Errors
    ///
    /// The key pair or certificate could not be made.
    pub fn generate(ip: IpAddr) -> Result<Self, String> {
        let made = rcgen::generate_simple_self_signed(vec![ip.to_string()])
            .map_err(|e| format!("make the handoff certificate: {e}"))?;
        let b64 = base64::engine::general_purpose::STANDARD;
        Ok(Self {
            certificate: b64.encode(made.cert.der()),
            key: orbit_proto::nats::Secret::new(b64.encode(made.signing_key.serialize_der())),
        })
    }

    fn der(&self) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), String> {
        let b64 = base64::engine::general_purpose::STANDARD;
        let cert = b64
            .decode(&self.certificate)
            .map_err(|_| "the handoff certificate is unreadable")?;
        let key = Zeroizing::new(
            b64.decode(self.key.expose())
                .map_err(|_| "the handoff key is unreadable")?,
        );
        Ok((cert, key))
    }

    /// SHA-256 (hex) of the certificate DER: what the destination pins.
    ///
    /// # Errors
    ///
    /// The certificate is unreadable.
    pub fn fingerprint(&self) -> Result<String, String> {
        Ok(hex(&Sha256::digest(self.der()?.0)))
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[expect(deprecated, reason = "Use the same ring provider as the agent")]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

/// The HMAC a request for `method` `path` carries: `Authorization: Orbit-Broker-Handoff <hex>`.
pub fn request_tag(key: &Key, operation: Uuid, method: &str, path: &str) -> String {
    let derived = derive(key, "pull", operation);
    let mut m = mac(derived.as_ref());
    m.update(method.as_bytes());
    m.update(b"\0");
    m.update(path.as_bytes());
    hex(&m.finalize().into_bytes())
}

fn tag_matches(key: &Key, operation: Uuid, method: &str, path: &str, tag: &str) -> bool {
    let Some(tag) = unhex(tag) else {
        return false;
    };
    let derived = derive(key, "pull", operation);
    let mut m = mac(derived.as_ref());
    m.update(method.as_bytes());
    m.update(b"\0");
    m.update(path.as_bytes());
    m.verify_slice(&tag).is_ok()
}

const SCHEME: &str = "Orbit-Broker-Handoff";

fn base_path(operation: Uuid) -> String {
    format!("/broker-handoff/v1/{operation}")
}

/// What the source serves, read at each request: the staged archive once exported, and the handoff's guards.
pub trait Exported: Send + 'static {
    /// The manifest and archive once the store is exported.
    fn exported(&self) -> Option<(BrokerManifest, PathBuf)>;
    /// Called before the first archive byte goes out; an error refuses (the export was revoked or retired).
    fn serving(&self) -> Result<(), String>;
    /// The destination reports that it accepts writes.
    fn accepted(&self) -> Result<(), String>;
    /// The handoff is over: the server ends.
    fn done(&self) -> bool;
}

/// One source's staged serving.
pub struct Serve {
    pub operation: Uuid,
    pub key: Zeroizing<Key>,
    pub puller: IpAddr,
    pub deadline: DateTime<Utc>,
    pub identity: Identity,
}

/// Serves `exported` on `listener` to the one puller until the deadline or [`Exported::done`]. Blocks; run it on its
/// own thread.
///
/// # Errors
///
/// The TLS identity is unusable or the listener fails.
pub fn serve(listener: TcpListener, serve: &Serve, exported: &impl Exported) -> Result<(), String> {
    let (cert, key) = serve.identity.der()?;
    let config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS: {e}"))?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.to_vec())),
        )
        .map_err(|e| format!("TLS: {e}"))?;
    let config = Arc::new(config);
    loop {
        let Ok(left) = (serve.deadline - Utc::now()).to_std() else {
            return Ok(());
        };
        if exported.done() {
            return Ok(());
        }
        let mut fds = [rustix::event::PollFd::new(
            &listener,
            rustix::event::PollFlags::IN,
        )];
        let timeout = rustix::event::Timespec::try_from(left).unwrap_or(rustix::event::Timespec {
            tv_sec: 3600,
            tv_nsec: 0,
        });
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(format!("wait for the puller: {e}")),
        }
        let (stream, peer) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::warn!(err = %e, "accept a broker handoff pull");
                continue;
            }
        };
        if canonical(peer.ip()) != canonical(serve.puller) {
            // Only the staged destination may pull; anyone else is dropped before TLS.
            continue;
        }
        if let Err(err) = answer(stream, Arc::clone(&config), serve, exported) {
            tracing::warn!(%err, "answer a broker handoff pull");
        }
    }
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn answer(
    tcp: TcpStream,
    config: Arc<rustls::ServerConfig>,
    serve: &Serve,
    exported: &impl Exported,
) -> Result<(), String> {
    tcp.set_read_timeout(Some(IO_TIMEOUT)).ok();
    tcp.set_write_timeout(Some(IO_TIMEOUT)).ok();
    let conn = rustls::ServerConnection::new(config).map_err(|e| format!("TLS: {e}"))?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let head = read_head(&mut tls)?;
    let mut lines = head.lines();
    let mut request = lines.next().unwrap_or_default().split(' ');
    let (method, path) = (
        request.next().unwrap_or_default().to_owned(),
        request.next().unwrap_or_default().to_owned(),
    );
    let tag = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("authorization"))
        .and_then(|(_, value)| value.trim().strip_prefix(SCHEME))
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let base = base_path(serve.operation);
    let what = path.strip_prefix(&base).unwrap_or_default();
    let respond = |tls: &mut rustls::StreamOwned<_, _>, status: &str, body: &[u8]| {
        write_response(tls, status, body.len() as u64, &mut &body[..])
    };
    if what.is_empty() {
        return respond(&mut tls, "404 Not Found", b"");
    }
    if !tag_matches(&serve.key, serve.operation, &method, &path, &tag) {
        return respond(&mut tls, "401 Unauthorized", b"");
    }
    match (method.as_str(), what) {
        ("GET", "/manifest") => match exported.exported() {
            Some((manifest, _)) => {
                let body = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
                respond(&mut tls, "200 OK", &body)
            }
            None => respond(&mut tls, "503 Service Unavailable", b""),
        },
        ("GET", "/archive") => match exported.exported() {
            Some((manifest, archive)) => {
                if let Err(err) = exported.serving() {
                    return respond(&mut tls, "410 Gone", err.as_bytes());
                }
                let mut file =
                    File::open(&archive).map_err(|e| format!("open {}: {e}", archive.display()))?;
                write_response(&mut tls, "200 OK", manifest.archive_size, &mut file)
            }
            None => respond(&mut tls, "503 Service Unavailable", b""),
        },
        ("POST", "/accepted") => match exported.accepted() {
            Ok(()) => respond(&mut tls, "204 No Content", b""),
            Err(err) => respond(&mut tls, "500 Internal Server Error", err.as_bytes()),
        },
        _ => respond(&mut tls, "404 Not Found", b""),
    }
}

fn read_head(stream: &mut impl Read) -> Result<String, String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEAD {
            return Err("the head is too long".into());
        }
        match stream.read(&mut byte) {
            Ok(0) => return Err("the peer closed before the head ended".into()),
            Ok(_) => head.push(byte[0]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("read the head: {e}")),
        }
    }
    String::from_utf8(head).map_err(|_| "the head is not UTF-8".into())
}

fn write_response(
    tls: &mut rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    status: &str,
    len: u64,
    body: &mut impl Read,
) -> Result<(), String> {
    let io = |e: io::Error| format!("write the response: {e}");
    write!(
        tls,
        "HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    )
    .map_err(io)?;
    let sent = io::copy(&mut body.take(len), tls).map_err(io)?;
    if sent != len {
        return Err("the body ended early".into());
    }
    tls.conn.send_close_notify();
    tls.flush().map_err(io)
}

/// Trusts exactly one certificate, by the SHA-256 of its DER, and checks the handshake signatures with it.
#[derive(Debug)]
struct Pinned {
    sha256: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if hex(&Sha256::digest(end_entity.as_ref())) == self.sha256 {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The destination's staged pull from one source.
pub struct Pull {
    pub source: SocketAddr,
    pub certificate_sha256: String,
    pub operation: Uuid,
    pub key: Zeroizing<Key>,
}

/// How a request ended.
enum Reply {
    Ok(Box<dyn Read>, u64),
    /// The source has not exported yet, or cannot be reached yet: try again.
    NotYet(String),
    Refused(String),
}

impl Pull {
    fn request(&self, method: &str, what: &str) -> Reply {
        match self.try_request(method, what) {
            Ok(reply) => reply,
            // A source that restarts or is not listening yet is tried again until the deadline.
            Err(err) => Reply::NotYet(err),
        }
    }

    fn try_request(&self, method: &str, what: &str) -> Result<Reply, String> {
        let provider = provider();
        let config = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned {
                sha256: self.certificate_sha256.clone(),
                provider,
            }))
            .with_no_client_auth();
        let tcp = TcpStream::connect_timeout(&self.source, Duration::from_secs(10))
            .map_err(|e| format!("connect to {}: {e}", self.source))?;
        tcp.set_read_timeout(Some(IO_TIMEOUT)).ok();
        tcp.set_write_timeout(Some(IO_TIMEOUT)).ok();
        let name = ServerName::IpAddress(self.source.ip().into());
        let conn = rustls::ClientConnection::new(Arc::new(config), name)
            .map_err(|e| format!("TLS: {e}"))?;
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let path = format!("{}{what}", base_path(self.operation));
        let tag = request_tag(&self.key, self.operation, method, &path);
        write!(
            tls,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: {SCHEME} {tag}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            self.source
        )
        .and_then(|()| tls.flush())
        .map_err(|e| format!("send the request: {e}"))?;
        let head = read_head(&mut tls)?;
        let mut lines = head.lines();
        let status: u16 = lines
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .and_then(|code| code.parse().ok())
            .ok_or("the source answered no status")?;
        let len: u64 = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse().ok())
            .ok_or("the source answered no length")?;
        let body = Box::new(tls.take(len));
        Ok(match status {
            200 | 204 => Reply::Ok(body, len),
            503 => Reply::NotYet("the source has not exported yet".into()),
            _ => {
                let mut text = String::new();
                let _ = body.take(1024).read_to_string(&mut text);
                Reply::Refused(format!("the source answered {status}: {text}"))
            }
        })
    }

    /// Pulls the manifest and the archive into the folder `dir`, trying again while the source has not exported or
    /// cannot be reached, until `deadline`. Answers the manifest and the archive, checked against it.
    ///
    /// # Errors
    ///
    /// The deadline passed, the source refused, or the archive does not match its manifest.
    pub fn pull(
        &self,
        dir: &Path,
        deadline: DateTime<Utc>,
    ) -> Result<(BrokerManifest, PathBuf), String> {
        let manifest: BrokerManifest = {
            let (mut body, _) = self.until(deadline, "GET", "/manifest")?;
            let mut text = Vec::new();
            body.by_ref()
                .take(1 << 20)
                .read_to_end(&mut text)
                .map_err(|e| format!("read the manifest: {e}"))?;
            serde_json::from_slice(&text).map_err(|e| format!("parse the manifest: {e}"))?
        };
        manifest
            .validate()
            .map_err(|e| format!("the manifest is invalid: {e}"))?;
        if manifest.operation_id != self.operation {
            return Err("the manifest belongs to another operation".into());
        }
        let archive = dir.join("archive.bin");
        let (mut body, len) = self.until(deadline, "GET", "/archive")?;
        if len != manifest.archive_size {
            return Err("the source sends another size than its manifest names".into());
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&archive)
            .map_err(|e| format!("create {}: {e}", archive.display()))?;
        let mut hashing = Hashing::new(&mut file);
        let got =
            io::copy(&mut body, &mut hashing).map_err(|e| format!("pull the archive: {e}"))?;
        let (_, _, sha) = hashing.finish();
        file.sync_all()
            .map_err(|e| format!("sync {}: {e}", archive.display()))?;
        if got != manifest.archive_size || sha != manifest.archive_sha256 {
            let _ = fs::remove_file(&archive);
            return Err("the pulled archive does not match its manifest".into());
        }
        Ok((manifest, archive))
    }

    /// Tells the source that this destination accepts writes, so it never restarts.
    ///
    /// # Errors
    ///
    /// The source could not be reached or refused.
    pub fn report_accepted(&self) -> Result<(), String> {
        match self.request("POST", "/accepted") {
            Reply::Ok(..) => Ok(()),
            Reply::NotYet(err) | Reply::Refused(err) => Err(err),
        }
    }

    fn until(
        &self,
        deadline: DateTime<Utc>,
        method: &str,
        what: &str,
    ) -> Result<(Box<dyn Read>, u64), String> {
        let mut delay = Duration::from_millis(100);
        loop {
            match self.request(method, what) {
                Reply::Ok(body, len) => return Ok((body, len)),
                Reply::Refused(err) => return Err(err),
                Reply::NotYet(err) => {
                    let Ok(left) = (deadline - Utc::now()).to_std() else {
                        return Err(format!("the handoff deadline passed: {err}"));
                    };
                    // A bounded back-off against a remote that has nothing to notify us with.
                    std::thread::sleep(delay.min(left));
                    delay = (delay * 2).min(Duration::from_secs(2));
                }
            }
        }
    }
}

/// The fixtures the handoff's tests share, here and in the Technician: an operation key, a populated store and a tree
/// reader.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[allow(clippy::unwrap_used, clippy::missing_panics_doc)]
pub mod test_support {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    use super::Key;

    pub const KEY: Key = [7u8; 32];

    /// A store as nats-server lays it out, with a stream's blocks, a durable consumer's state (its ack floor and
    /// pending deliveries) and a KV bucket.
    pub fn populate(store: &Path) {
        let files: &[(&str, &[u8])] = &[
            (
                "jetstream/ORBIT/streams/ORDERS/meta.inf",
                b"{\"name\":\"ORDERS\"}",
            ),
            (
                "jetstream/ORBIT/streams/ORDERS/msgs/1.blk",
                &[1, 2, 3, 4, 5, 6, 7, 8],
            ),
            ("jetstream/ORBIT/streams/ORDERS/msgs/2.blk", &[9; 3000]),
            (
                "jetstream/ORBIT/streams/ORDERS/obs/node-a/meta.inf",
                b"{\"durable_name\":\"node-a\"}",
            ),
            (
                "jetstream/ORBIT/streams/ORDERS/obs/node-a/o.dat",
                b"ack_floor=41 pending=42,43",
            ),
            (
                "jetstream/ORBIT/streams/KV_presence/msgs/1.blk",
                b"node-a=up",
            ),
            (
                "jetstream/ORBIT/streams/KV_presence/obs/watch/o.dat",
                b"ack_floor=7",
            ),
        ];
        for (path, bytes) in files {
            let path = store.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
        }
        fs::create_dir_all(store.join("jetstream/ORBIT/streams/EMPTY")).unwrap();
        fs::set_permissions(
            store.join("jetstream/ORBIT/streams/ORDERS/obs/node-a/o.dat"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
    }

    /// Every file under `root` with its bytes and mode.
    pub fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>, u32)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::metadata(&path).unwrap();
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                if meta.is_dir() {
                    out.push((rel, Vec::new(), meta.permissions().mode() & 0o7777));
                    stack.push(path);
                } else {
                    out.push((
                        rel,
                        fs::read(&path).unwrap(),
                        meta.permissions().mode() & 0o7777,
                    ));
                }
            }
        }
        out.sort();
        out
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    use super::test_support::*;

    #[test]
    fn a_sealed_archive_refuses_another_key_operation_or_a_cut() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        populate(&store);
        let op = Uuid::from_u128(9);
        let archive = dir.path().join("archive.bin");
        let manifest = export(&store, &KEY, op, None, &archive).unwrap();
        // Nothing of the store is readable in the archive.
        let bytes = fs::read(&archive).unwrap();
        assert!(!bytes.windows(9).any(|w| w == b"ack_floor"));

        let wrong_key = [8u8; 32];
        assert!(import(&archive, &manifest, &wrong_key, &dir.path().join("a")).is_err());
        assert!(
            !dir.path().join("a").exists(),
            "a failed import leaves no staging"
        );

        // A cut archive with a manifest that matches its bytes still fails: the last chunk is missing.
        let cut = dir.path().join("cut.bin");
        fs::write(&cut, &bytes[..bytes.len() - 20]).unwrap();
        let (size, sha) = file_digest(&cut).unwrap();
        let forged = BrokerManifest {
            archive_size: size,
            archive_sha256: sha,
            ..manifest.clone()
        };
        let err = import(&cut, &forged, &KEY, &dir.path().join("b")).unwrap_err();
        assert!(err.contains("cut"), "{err}");

        // A manifest that does not match the archive is refused before anything is decrypted.
        let other = BrokerManifest {
            archive_size: manifest.archive_size + 1,
            ..manifest
        };
        let err = import(&archive, &other, &KEY, &dir.path().join("c")).unwrap_err();
        assert!(err.contains("manifest"), "{err}");
    }

    struct Staged {
        exported: Mutex<Option<(BrokerManifest, PathBuf)>>,
        served: Mutex<usize>,
        accepted: Mutex<bool>,
    }

    impl Exported for Arc<Staged> {
        fn exported(&self) -> Option<(BrokerManifest, PathBuf)> {
            self.exported.lock().unwrap().clone()
        }
        fn serving(&self) -> Result<(), String> {
            *self.served.lock().unwrap() += 1;
            Ok(())
        }
        fn accepted(&self) -> Result<(), String> {
            *self.accepted.lock().unwrap() = true;
            Ok(())
        }
        fn done(&self) -> bool {
            *self.accepted.lock().unwrap()
        }
    }

    #[test]
    fn the_staged_pull_runs_over_pinned_https_and_refuses_a_wrong_key_or_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        populate(&store);
        let op = Uuid::from_u128(11);
        let archive = dir.path().join("archive.bin");
        let manifest = export(&store, &KEY, op, Some("hub".into()), &archive).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let identity = Identity::generate(addr.ip()).unwrap();
        let fingerprint = identity.fingerprint().unwrap();
        let staged = Arc::new(Staged {
            exported: Mutex::new(None),
            served: Mutex::new(0),
            accepted: Mutex::new(false),
        });
        let serving = Serve {
            operation: op,
            key: Zeroizing::new(KEY),
            puller: "127.0.0.1".parse().unwrap(),
            deadline: Utc::now() + chrono::Duration::seconds(60),
            identity,
        };
        let server = {
            let staged = Arc::clone(&staged);
            std::thread::spawn(move || serve(listener, &serving, &staged))
        };
        let pull = |key: Key, sha: &str| Pull {
            source: addr,
            certificate_sha256: sha.to_owned(),
            operation: op,
            key: Zeroizing::new(key),
        };
        // Not exported yet: the pull waits; a wrong key or pin is refused outright or never trusted.
        assert!(matches!(
            pull(KEY, &fingerprint).request("GET", "/manifest"),
            Reply::NotYet(_)
        ));
        *staged.exported.lock().unwrap() = Some((manifest.clone(), archive.clone()));
        assert!(matches!(
            pull([1; 32], &fingerprint).request("GET", "/archive"),
            Reply::Refused(err) if err.contains("401")
        ));
        assert!(matches!(
            pull(KEY, &"0".repeat(64)).request("GET", "/manifest"),
            Reply::NotYet(err) if err.contains("certificate") || err.contains("TLS") || err.contains("head")
        ));
        assert_eq!(*staged.served.lock().unwrap(), 0);

        let into = dir.path().join("pulled");
        fs::create_dir(&into).unwrap();
        let right = pull(KEY, &fingerprint);
        let (got, path) = right
            .pull(&into, Utc::now() + chrono::Duration::seconds(30))
            .unwrap();
        assert_eq!(got, manifest);
        assert_eq!(fs::read(&path).unwrap(), fs::read(&archive).unwrap());
        assert_eq!(*staged.served.lock().unwrap(), 1);
        right.report_accepted().unwrap();
        server.join().unwrap().unwrap();
    }
}
