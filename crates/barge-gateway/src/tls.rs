use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::{ClientHello, ParsedCertificate, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio_rustls::TlsAcceptor;

use crate::private_state::{atomic_write, private_dir, read_file};
use crate::registration::Shared;
use crate::Error;

/// PEM certificate chain and matching private key returned by an issuer.
pub struct Certificate {
    chain: Vec<u8>,
    key: Vec<u8>,
}

impl std::fmt::Debug for Certificate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Certificate")
            .finish_non_exhaustive()
    }
}

impl Certificate {
    /// Supply the leaf-first certificate chain and its PEM-encoded private key.
    pub fn from_pem(chain: Vec<u8>, key: Vec<u8>) -> Self {
        Self { chain, key }
    }

    fn into_bundle(self) -> Vec<u8> {
        let mut bundle = self.chain;
        bundle.push(b'\n');
        bundle.extend(self.key);
        bundle
    }
}

/// Certificate issuance seam. The host runs this on a blocking worker.
pub trait CertificateIssuer: std::fmt::Debug + Send + Sync + 'static {
    /// Issue a certificate for the normalized DNS name. The caller owns trust
    /// configuration and must use an isolated CA for a private fixture.
    fn issue(&self, name: &str) -> io::Result<Certificate>;

    /// An optional trust anchor used to verify issued and cached certificates.
    fn trust_anchor(&self) -> io::Result<Option<CertificateDer<'static>>> {
        Ok(None)
    }
}

/// Issue certificates with mkcert. No trust store installation is performed.
#[derive(Clone, Debug)]
pub struct Mkcert {
    program: PathBuf,
    ca_root: Option<PathBuf>,
    external_ca: bool,
}

impl Default for Mkcert {
    fn default() -> Self {
        Self::new("mkcert")
    }
}

impl Mkcert {
    /// Use this executable or resolve this command on the host's PATH.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            ca_root: None,
            external_ca: false,
        }
    }

    /// Set an explicit mkcert CA directory.
    #[must_use]
    pub fn with_ca_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.ca_root = Some(root.into());
        self.external_ca = false;
        self
    }

    /// Adopt an existing CA. The key must be an owner-controlled regular file.
    /// Issuance checks the files again so mkcert cannot silently create a new CA.
    pub fn with_existing_ca_root(mut self, root: impl Into<PathBuf>) -> io::Result<Self> {
        self = self.with_ca_root(root);
        self.external_ca = true;
        self.check_external_ca()?;
        Ok(self)
    }

    fn check_external_ca(&self) -> io::Result<()> {
        if let Some(root) = self.ca_root.as_deref().filter(|_| self.external_ca) {
            check_ca_file(&root.join("rootCA.pem"), false)?;
            check_ca_file(&root.join("rootCA-key.pem"), true)?;
        }
        Ok(())
    }

    /// Install or untrust this CA via mkcert as the host user.
    /// The caller chooses when to request trust-store changes.
    pub fn set_trust(&self, install: bool) -> io::Result<()> {
        if self.external_ca && !install {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot untrust an external CA",
            ));
        }
        let mut command = self.command()?;
        let arg = if install { "-install" } else { "-uninstall" };
        let output = command.arg(arg).output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "mkcert {arg} exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }

    fn command(&self) -> io::Result<Command> {
        self.check_external_ca()?;
        let mut command = Command::new(&self.program);
        if let Some(root) = &self.ca_root {
            command.env("CAROOT", root);
        }
        Ok(command)
    }
}

fn check_ca_file(path: &Path, private: bool) -> io::Result<()> {
    let metadata = path.symlink_metadata().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot read {}: {error}", path.display()),
        )
    })?;
    if !metadata.is_file()
        || (private
            && (metadata.uid() != crate::private_state::uid() || metadata.mode() & 0o066 != 0))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be a regular {}file",
                path.display(),
                if private {
                    "owner-controlled private key "
                } else {
                    ""
                }
            ),
        ));
    }
    Ok(())
}

impl CertificateIssuer for Mkcert {
    fn issue(&self, name: &str) -> io::Result<Certificate> {
        let name = crate::routes::normalize_name(name)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        issue_with_mkcert(self, &name)
    }

    fn trust_anchor(&self) -> io::Result<Option<CertificateDer<'static>>> {
        let Some(root) = &self.ca_root else {
            return Ok(None);
        };
        let pem = match fs::read(root.join("rootCA.pem")) {
            Ok(pem) => pem,
            Err(error) if !self.external_ca && error.kind() == io::ErrorKind::NotFound => {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        CertificateDer::from_pem_slice(&pem)
            .map(Some)
            .map_err(io::Error::other)
    }
}

fn issue_with_mkcert(mkcert: &Mkcert, name: &str) -> io::Result<Certificate> {
    let directory = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let chain = directory.path().join("chain.pem");
    let key = directory.path().join("key.pem");
    let mut command = mkcert.command()?;
    let output = command
        .arg("-cert-file")
        .arg(&chain)
        .arg("-key-file")
        .arg(&key)
        .arg(name)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "mkcert exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(Certificate::from_pem(fs::read(chain)?, fs::read(key)?))
}

#[derive(Debug)]
pub(crate) struct Cache {
    directory: PathBuf,
    issuer: Option<Arc<dyn CertificateIssuer>>,
}

impl Cache {
    pub(crate) fn open(
        directory: PathBuf,
        issuer: Option<Arc<dyn CertificateIssuer>>,
    ) -> Result<Self, Error> {
        private_dir(&directory)?;
        Ok(Self { directory, issuer })
    }

    pub(crate) async fn certificate(
        &self,
        name: &str,
        now: SystemTime,
    ) -> Result<Arc<CertifiedKey>, Error> {
        // The prefix marks cache-owned files and keeps the longest valid DNS
        // name within the typical 255-byte filename limit.
        let path = self.directory.join(format!("c-{name}"));
        match read_file(&path) {
            Ok(mut file) => {
                let mut bundle = vec![];
                file.read_to_end(&mut bundle)?;
                if let Ok(existing) = certified_key(name, &bundle, now, self.issuer.as_deref()) {
                    return Ok(Arc::new(existing));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(cert_error(name, error)),
        }

        let issuer = self
            .issuer
            .clone()
            .ok_or_else(|| cert_error(name, "configure a certificate issuer"))?;
        let issue_name = name.to_owned();
        let certificate = tokio::task::spawn_blocking(move || issuer.issue(&issue_name))
            .await
            .map_err(|error| cert_error(name, error))?
            .map_err(|error| cert_error(name, error))?;
        let bundle = certificate.into_bundle();
        // The issuer stamps notBefore at issue time, which can be a second or
        // more after `now` was sampled. Check a fresh certificate at the later
        // of the two.
        let issued_at = now.max(SystemTime::now());
        let certified = certified_key(name, &bundle, issued_at, self.issuer.as_deref())?;
        atomic_write(&path, &bundle)??;
        Ok(Arc::new(certified))
    }

    pub(crate) fn prune(
        &self,
        named: impl Fn(&str) -> bool,
        min_age: Duration,
        now: SystemTime,
    ) -> io::Result<()> {
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(name) = filename.to_str().and_then(|file| file.strip_prefix("c-")) else {
                continue;
            };
            if named(name) || crate::routes::normalize_name(name).as_deref().ok() != Some(name) {
                continue;
            }
            // Unknown files, symlinks and files with unknown age stay put.
            let Ok(file) = read_file(&entry.path()) else {
                continue;
            };
            let Ok(modified) = file.metadata().and_then(|metadata| metadata.modified()) else {
                continue;
            };
            if now.duration_since(modified).is_ok_and(|age| age >= min_age) {
                match fs::remove_file(entry.path()) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}

fn certified_key(
    name: &str,
    bundle: &[u8],
    now: SystemTime,
    issuer: Option<&dyn CertificateIssuer>,
) -> Result<CertifiedKey, Error> {
    let certs = CertificateDer::pem_slice_iter(bundle)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| cert_error(name, error))?;
    let (leaf, chain) = certs
        .split_first()
        .ok_or_else(|| cert_error(name, "certificate chain is empty"))?;
    let parsed = ParsedCertificate::try_from(leaf).map_err(|error| cert_error(name, error))?;
    let server_name = ServerName::try_from(name).map_err(|error| cert_error(name, error))?;
    verify_server_name(&parsed, &server_name).map_err(|error| cert_error(name, error))?;

    let provider = rustls::crypto::aws_lc_rs::default_provider();
    if let Some(anchor) = issuer
        .map(CertificateIssuer::trust_anchor)
        .transpose()
        .map_err(|error| cert_error(name, error))?
        .flatten()
    {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(anchor).map_err(|error| cert_error(name, error))?;
        verify_server_cert_signed_by_trust_anchor(
            &parsed,
            &roots,
            chain,
            UnixTime::since_unix_epoch(now.duration_since(UNIX_EPOCH).unwrap_or_default()),
            provider.signature_verification_algorithms.all,
        )
        .map_err(|error| cert_error(name, error))?;
    }

    let (_, leaf) = x509_parser::parse_x509_certificate(leaf.as_ref())
        .map_err(|error| cert_error(name, error))?;
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let now = i64::try_from(now).map_err(|error| cert_error(name, error))?;
    if now < leaf.validity().not_before.timestamp() || now > leaf.validity().not_after.timestamp() {
        return Err(cert_error(
            name,
            "certificate is outside its validity period",
        ));
    }

    let key = PrivateKeyDer::from_pem_slice(bundle).map_err(|error| cert_error(name, error))?;
    let certified =
        CertifiedKey::from_der(certs, key, &provider).map_err(|error| cert_error(name, error))?;
    certified
        .keys_match()
        .map_err(|error| cert_error(name, error))?;
    Ok(certified)
}

fn cert_error(name: &str, reason: impl std::fmt::Display) -> Error {
    Error::Certificate {
        name: name.to_owned(),
        reason: reason.to_string(),
    }
}

#[derive(Debug)]
struct Resolver(Arc<Shared>);

impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = crate::routes::normalize_name(hello.server_name()?).ok()?;
        self.0.route(&name)?.certificate
    }
}

pub(crate) fn acceptor(state: Arc<Shared>) -> Result<TlsAcceptor, Error> {
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| cert_error("listener", error))?
    .with_no_client_auth()
    .with_cert_resolver(Arc::new(Resolver(state)));
    Ok(TlsAcceptor::from(Arc::new(config)))
}
