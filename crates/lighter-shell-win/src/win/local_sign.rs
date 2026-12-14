//! Signing the sparse package on this PC.
//!
//! Windows registers a package with an external location only when its signature chains to a
//! certificate the PC trusts. Lighter ships `Lighter.ShellExtension.msix` unsigned, and every
//! install signs a copy with a self-signed certificate whose private key exists only for the one
//! signing call:
//!
//! 1. copy the package into a fresh work folder and check that the copy's SHA-256 equals what was
//!    read from the source;
//! 2. create an RSA-3072 CNG key and a self-signed certificate for it: subject = the package
//!    publisher, SHA-256, code signing only, `cA=false`, valid from a day ago to 2049-12-31,
//!    friendly name [`MARKER`]. `SignerSignEx2` rejects an ephemeral (unnamed) key with
//!    `CRYPT_E_NOT_FOUND`, so the key is persisted under a random name in the user's key store
//!    (the machine's for all-users installs), export not allowed, silent, and deleted in step 4;
//! 3. sign the copy with `SignerSignEx2` from System32's `MSSign32.dll`, SHA-256 (the block map's
//!    algorithm), no timestamp;
//! 4. delete the key with `NCryptDeleteKey` (also on every failure path) and check that it can no
//!    longer be opened, that the certificate that gets trusted carries no key, and that no `My`
//!    store holds it;
//! 5. trust the public certificate in `TrustedPeople` of the current user, or of the machine for
//!    all-users installs. Never `Root`.
//!
//! The certificate validates exactly the bytes signed here: nobody, Lighter included, can sign
//! anything else with it afterwards.

use std::ffi::c_void;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{FILETIME, FreeLibrary, GetLastError, HLOCAL, LocalFree, SYSTEMTIME, WIN32_ERROR};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::Cryptography::{
    BCRYPT_RSA_ALGORITHM, BCRYPT_SHA256_ALGORITHM, CALG_SHA_256, CERT_BASIC_CONSTRAINTS2_INFO, CERT_CONTEXT,
    CERT_CREATE_SELFSIGN_NO_KEY_INFO, CERT_EXTENSION, CERT_EXTENSIONS, CERT_FIND_SHA1_HASH, CERT_FRIENDLY_NAME_PROP_ID,
    CERT_KEY_CONTEXT_PROP_ID, CERT_KEY_PROV_INFO_PROP_ID, CERT_KEY_SPEC, CERT_NAME_STR_REVERSE_FLAG,
    CERT_NCRYPT_KEY_HANDLE_PROP_ID, CERT_OPEN_STORE_FLAGS, CERT_QUERY_ENCODING_TYPE,
    CERT_SET_PROPERTY_INHIBIT_PERSIST_FLAG, CERT_SHA1_HASH_PROP_ID, CERT_STORE_ADD_NEW, CERT_STORE_OPEN_EXISTING_FLAG,
    CERT_STORE_PROV_SYSTEM_REGISTRY_W, CERT_STORE_PROV_SYSTEM_W, CERT_STORE_READONLY_FLAG, CERT_STRING_TYPE,
    CERT_SYSTEM_STORE_CURRENT_USER, CERT_SYSTEM_STORE_LOCAL_MACHINE, CERT_X500_NAME_STR, CRYPT_ALGORITHM_IDENTIFIER,
    CRYPT_BIT_BLOB, CRYPT_ENCODE_OBJECT_FLAGS, CRYPT_INTEGER_BLOB, CRYPT_KEY_FLAGS, CRYPT_KEY_PROV_INFO,
    CRYPT_MACHINE_KEYSET, CTL_USAGE, CertAddCertificateContextToStore, CertCloseStore, CertCreateCertificateContext,
    CertCreateSelfSignCertificate, CertDeleteCertificateFromStore, CertDuplicateCertificateContext,
    CertEnumCertificatesInStore, CertFindCertificateInStore, CertFreeCertificateContext,
    CertGetCertificateContextProperty, CertNameToStrW, CertOpenStore, CertSetCertificateContextProperty,
    CertStrToNameW, CryptEncodeObjectEx, CryptHashCertificate2, HCERTSTORE, HCRYPTPROV_OR_NCRYPT_KEY_HANDLE,
    MS_KEY_STORAGE_PROVIDER, NCRYPT_EXPORT_POLICY_PROPERTY, NCRYPT_FLAGS, NCRYPT_HANDLE, NCRYPT_KEY_HANDLE,
    NCRYPT_LENGTH_PROPERTY, NCRYPT_MACHINE_KEY_FLAG, NCRYPT_PROV_HANDLE, NCRYPT_SILENT_FLAG, NCryptCreatePersistedKey,
    NCryptDeleteKey, NCryptEnumKeys, NCryptFinalizeKey, NCryptFreeBuffer, NCryptFreeObject, NCryptKeyName,
    NCryptOpenKey, NCryptOpenStorageProvider, NCryptSetProperty, SIGNER_CERT, SIGNER_CERT_0, SIGNER_CERT_POLICY_CHAIN,
    SIGNER_CERT_STORE, SIGNER_CERT_STORE_INFO, SIGNER_CONTEXT, SIGNER_FILE_INFO, SIGNER_NO_ATTR, SIGNER_PROVIDER_INFO,
    SIGNER_SIGNATURE_INFO, SIGNER_SUBJECT_FILE, SIGNER_SUBJECT_INFO, SIGNER_SUBJECT_INFO_0, X509_ASN_ENCODING,
    X509_BASIC_CONSTRAINTS2, X509_ENHANCED_KEY_USAGE, X509_KEY_USAGE, szOID_BASIC_CONSTRAINTS2,
    szOID_ENHANCED_KEY_USAGE, szOID_KEY_USAGE, szOID_PKIX_KP_CODE_SIGNING, szOID_RSA_SHA256RSA,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CheckTokenMembership, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid,
    GetAce, GetLengthSid, GetTokenInformation, INHERIT_ONLY_ACE, IsWellKnownSid, LookupAccountSidW,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SID_NAME_USE, TOKEN_QUERY, TOKEN_USER,
    TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::Win32::Storage::Packaging::Appx::{
    APPX_FOOTPRINT_FILE_TYPE_SIGNATURE, AppxFactory, IAppxFactory, IAppxManifestPackageId,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, STGM_READ, STGM_SHARE_DENY_WRITE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::SystemInformation::GetSystemTime;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHCreateStreamOnFileEx, SHGetKnownFolderPath};
use windows_core::{GUID, HRESULT, IUnknown, Interface, PCSTR, PCWSTR, PSTR, PWSTR, s, w};

use super::error::{Context, ShellError};
use super::wide::{CoTaskString, wide, wide_os};
use crate::manifest::{PACKAGE_FILE_NAME, PACKAGE_NAME, PackageVersion};

/// Friendly name of every certificate `lighter shell install` trusts. Uninstall also finds
/// certificates by it (with the package publisher as subject) when the state record is lost.
pub const MARKER: &str = "Lighter shell extension (this PC only)";

/// Name of the per-install work folders, under the data folder (per user) or the install
/// directory (all users).
pub(crate) const WORK_FOLDER: &str = "shell";
/// Name prefix of the signing key while it exists.
const KEY_PREFIX: &str = "Lighter shell signing ";

/// A package larger than this is not Lighter's (the real one is tens of kilobytes).
const MAX_PACKAGE_BYTES: u64 = 64 << 20;
/// `cA=false` certificates are valid until the last instant UTCTime can express.
const NOT_AFTER: SYSTEMTIME = SYSTEMTIME {
    wYear: 2049,
    wMonth: 12,
    wDayOfWeek: 0,
    wDay: 31,
    wHour: 23,
    wMinute: 59,
    wSecond: 59,
    wMilliseconds: 0,
};
const RSA_BITS: u32 = 3072;
/// `TrustedInstaller`, the owner of Windows' own folders.
const TRUSTED_INSTALLER_SID: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
/// `OWNER RIGHTS`: an ACE for it limits what the owner may do.
const OWNER_RIGHTS_SID: &str = "S-1-3-4";
/// `CREATOR OWNER` and `CREATOR GROUP`: placeholders that only matter for inheritance.
const CREATOR_SIDS: [&str; 2] = ["S-1-3-0", "S-1-3-1"];

/// Who a registration is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The current user: `HKCU`, `CurrentUser\TrustedPeople`.
    User,
    /// Every account of the PC: `HKLM`, `LocalMachine\TrustedPeople`, a provisioned package.
    Machine,
}

impl Scope {
    fn store_location(self) -> u32 {
        match self {
            Scope::User => CERT_SYSTEM_STORE_CURRENT_USER,
            Scope::Machine => CERT_SYSTEM_STORE_LOCAL_MACHINE,
        }
    }

    /// `CurrentUser\TrustedPeople` or `LocalMachine\TrustedPeople`.
    pub fn trust_store(self) -> &'static str {
        match self {
            Scope::User => r"CurrentUser\TrustedPeople",
            Scope::Machine => r"LocalMachine\TrustedPeople",
        }
    }
}

/// What failed while setting up the top-level menu, for `lighter shell status` and the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Unregister,
    WorkFolder,
    Copy,
    ReadPackage,
    Certificate,
    Sign,
    DestroyKey,
    Trust,
    Register,
}

impl Step {
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Step::Unregister => "removing the previous registration",
            Step::WorkFolder => "creating the work folder",
            Step::Copy => "copying the package",
            Step::ReadPackage => "reading the package",
            Step::Certificate => "creating the certificate",
            Step::Sign => "signing the package",
            Step::DestroyKey => "destroying the signing key",
            Step::Trust => "trusting the certificate",
            Step::Register => "registering the package",
        }
    }
}

/// A failed step and its error.
#[derive(Debug)]
pub(crate) struct StepError {
    pub(crate) step: Step,
    pub(crate) error: ShellError,
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.error {
            // These already name what failed.
            ShellError::Deployment { .. } => write!(f, "{}", self.error),
            error => write!(f, "{} failed: {error}", self.step.describe()),
        }
    }
}

impl From<StepError> for String {
    fn from(error: StepError) -> String {
        error.to_string()
    }
}

pub(crate) trait AtStep<T> {
    fn at(self, step: Step) -> Result<T, StepError>;
}

impl<T> AtStep<T> for Result<T, ShellError> {
    fn at(self, step: Step) -> Result<T, StepError> {
        self.map_err(|error| StepError { step, error })
    }
}

// -------------------------------------------------------------------------------------------
// The package

/// The identity in a package's manifest, and whether it is signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PackageIdentity {
    pub(crate) name: String,
    pub(crate) publisher: String,
    pub(crate) version: PackageVersion,
    pub(crate) family_name: String,
    pub(crate) full_name: String,
    pub(crate) signed: bool,
}

fn take_string(text: windows_core::Result<PWSTR>) -> windows_core::Result<String> {
    // SAFETY: Appx getters return CoTaskMemAlloc'd strings owned by the caller.
    let text = unsafe { CoTaskString::new(text?) };
    Ok(String::from_utf16_lossy(text.as_wide()))
}

/// Reads the manifest identity with the Appx packaging API, which also validates the package's
/// block map. Needs COM on the calling thread.
pub(crate) fn read_package(path: &Path) -> Result<PackageIdentity, ShellError> {
    let name = wide_os(path.as_os_str());
    let shown = path.display();
    // SAFETY: plain COM calls on this thread; every string returned is freed by `take_string`.
    unsafe {
        let factory: IAppxFactory = CoCreateInstance(&AppxFactory, None, CLSCTX_INPROC_SERVER)
            .context(|| "starting the Appx packaging API".to_owned())?;
        let stream =
            SHCreateStreamOnFileEx(PCWSTR(name.as_ptr()), (STGM_READ | STGM_SHARE_DENY_WRITE).0, 0, false, None)
                .context(|| format!("opening {shown}"))?;
        let reader = factory.CreatePackageReader(&stream).context(|| format!("reading {shown}"))?;
        let id: IAppxManifestPackageId = reader
            .GetManifest()
            .and_then(|manifest| manifest.GetPackageId())
            .context(|| format!("reading the manifest of {shown}"))?;
        let version = id.GetVersion().context(|| format!("reading the version of {shown}"))?;
        let signed = match reader.GetFootprintFile(APPX_FOOTPRINT_FILE_TYPE_SIGNATURE) {
            Ok(_) => true,
            Err(e) if is_missing_file(e.code()) => false,
            Err(e) => return Err(ShellError::os(format!("looking for the signature of {shown}"), &e)),
        };
        let field = |value: windows_core::Result<PWSTR>, what: &str| {
            take_string(value).context(|| format!("reading the {what} of {shown}"))
        };
        Ok(PackageIdentity {
            name: field(id.GetName(), "name")?,
            publisher: field(id.GetPublisher(), "publisher")?,
            version: PackageVersion([
                (version >> 48) as u16,
                (version >> 32) as u16,
                (version >> 16) as u16,
                version as u16,
            ]),
            family_name: field(id.GetPackageFamilyName(), "family name")?,
            full_name: field(id.GetPackageFullName(), "full name")?,
            signed,
        })
    }
}

/// The HRESULTs the Appx reader gives for a footprint file the package does not have.
fn is_missing_file(code: HRESULT) -> bool {
    matches!(
        code.0 as u32,
        // HRESULT_FROM_WIN32(ERROR_NOT_FOUND), (ERROR_FILE_NOT_FOUND), APPX_E_MISSING_REQUIRED_FILE
        0x8007_0490 | 0x8007_0002 | 0x8008_0203
    )
}

/// SHA-256 of `data` through CryptoAPI (CNG underneath).
fn sha256(data: &[u8]) -> Result<[u8; 32], ShellError> {
    let mut hash = [0u8; 32];
    let mut len = hash.len() as u32;
    // SAFETY: `hash` provides `len` writable bytes.
    unsafe { CryptHashCertificate2(BCRYPT_SHA256_ALGORITHM, 0, None, Some(data), Some(hash.as_mut_ptr()), &mut len) }
        .context(|| "hashing the package".to_owned())?;
    Ok(hash)
}

fn read_limited(path: &Path) -> Result<Vec<u8>, ShellError> {
    let file = fs::File::open(path).map_err(|e| ShellError::io(format!("opening {}", path.display()), e))?;
    let mut bytes = Vec::new();
    file.take(MAX_PACKAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ShellError::io(format!("reading {}", path.display()), e))?;
    if bytes.len() as u64 > MAX_PACKAGE_BYTES {
        return Err(ShellError::Unavailable(format!(
            "{} is larger than {} MiB, so it is not Lighter's shell package",
            path.display(),
            MAX_PACKAGE_BYTES >> 20
        )));
    }
    Ok(bytes)
}

/// Copies `source` to the new file `dest` and checks that the copy's SHA-256 equals the bytes
/// read from the source.
fn copy_verified(source: &Path, dest: &Path) -> Result<(), ShellError> {
    let bytes = read_limited(source)?;
    let expected = sha256(&bytes)?;
    let write = || -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(dest)?;
        file.write_all(&bytes)?;
        file.sync_all()
    };
    write().map_err(|e| ShellError::io(format!("writing {}", dest.display()), e))?;
    if sha256(&read_limited(dest)?)? != expected {
        return Err(ShellError::Unavailable(format!("the copy {} differs from {}", dest.display(), source.display())));
    }
    Ok(())
}

/// `%LOCALAPPDATA%\Lighter`.
pub(crate) fn user_data_dir() -> Result<PathBuf, ShellError> {
    // SAFETY: the returned string is owned by us and freed by CoTaskString.
    let folder = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None) }
        .context(|| "finding %LOCALAPPDATA%".to_owned())?;
    // SAFETY: SHGetKnownFolderPath returns a CoTaskMemAlloc'd string.
    let folder = unsafe { CoTaskString::new(folder) };
    Ok(folder.to_path().join("Lighter"))
}

/// The folder that holds the work folders of `scope`.
pub(crate) fn work_root(scope: Scope, install_dir: &Path) -> Result<PathBuf, ShellError> {
    Ok(match scope {
        Scope::User => user_data_dir()?.join(WORK_FOLDER),
        Scope::Machine => install_dir.join(WORK_FOLDER),
    })
}

fn random_hex() -> String {
    GUID::new().map_or_else(|_| format!("{:x}", std::process::id()), |g| format!("{:032x}", g.to_u128()))
}

/// A fresh, empty directory under `root` (never one that existed before).
fn fresh_dir(root: &Path) -> Result<PathBuf, ShellError> {
    fs::create_dir_all(root).map_err(|e| ShellError::io(format!("creating {}", root.display()), e))?;
    let dir = root.join(random_hex());
    fs::create_dir(&dir).map_err(|e| ShellError::io(format!("creating {}", dir.display()), e))?;
    Ok(dir)
}

/// A copy of the package, signed on this PC, and the certificate now trusted for it.
#[derive(Debug)]
pub(crate) struct SignedPackage {
    pub(crate) path: PathBuf,
    pub(crate) work_dir: PathBuf,
    pub(crate) identity: PackageIdentity,
    pub(crate) thumbprint: String,
}

/// Steps 1 to 5 of the module documentation. On failure everything created so far (work folder,
/// trusted certificate) is removed again. Needs COM on the calling thread.
pub(crate) fn sign_copy(scope: Scope, source: &Path, work_root: &Path) -> Result<SignedPackage, StepError> {
    let work_dir = fresh_dir(work_root).at(Step::WorkFolder)?;
    let signed = sign_in(scope, source, &work_dir);
    if signed.is_err() {
        let _ = fs::remove_dir_all(&work_dir);
        let _ = fs::remove_dir(work_root);
    }
    signed
}

fn sign_in(scope: Scope, source: &Path, work_dir: &Path) -> Result<SignedPackage, StepError> {
    let path = work_dir.join(PACKAGE_FILE_NAME);
    copy_verified(source, &path).at(Step::Copy)?;
    let identity = read_package(&path).at(Step::ReadPackage)?;
    if identity.name != PACKAGE_NAME {
        return Err(StepError {
            step: Step::ReadPackage,
            error: ShellError::Unavailable(format!(
                "{} is the package {:?}, not {PACKAGE_NAME}",
                source.display(),
                identity.name
            )),
        });
    }
    if identity.signed {
        return Err(StepError {
            step: Step::ReadPackage,
            error: ShellError::Unavailable(format!("{} is already signed", source.display())),
        });
    }
    let certificate = SigningCertificate::create(&identity.publisher, scope).at(Step::Certificate)?;
    sign_package(&path, &certificate.context).at(Step::Sign)?;
    let encoded = certificate.destroy_key().at(Step::DestroyKey)?;
    let public = verified_public_certificate(&encoded).at(Step::DestroyKey)?;
    let thumbprint = thumbprint(&public).at(Step::Trust)?;
    trust(scope, &public).at(Step::Trust)?;
    Ok(SignedPackage {
        path,
        work_dir: work_dir.to_path_buf(),
        identity: PackageIdentity { signed: true, ..identity },
        thumbprint,
    })
}

// -------------------------------------------------------------------------------------------
// Certificates

/// An owned certificate context.
struct Certificate(*const CERT_CONTEXT);

impl Drop for Certificate {
    fn drop(&mut self) {
        // SAFETY: the context is owned here and freed exactly once.
        unsafe {
            let _ = CertFreeCertificateContext(Some(self.0));
        }
    }
}

impl Certificate {
    fn context(&self) -> &CERT_CONTEXT {
        // SAFETY: non-null for the lifetime of `self` (checked at construction).
        unsafe { &*self.0 }
    }

    fn encoded(&self) -> Vec<u8> {
        let context = self.context();
        // SAFETY: CryptoAPI guarantees `cbCertEncoded` readable bytes at `pbCertEncoded`.
        unsafe { std::slice::from_raw_parts(context.pbCertEncoded, context.cbCertEncoded as usize) }.to_vec()
    }

    fn property(&self, id: u32) -> Option<Vec<u8>> {
        let mut size = 0u32;
        // SAFETY: size query.
        unsafe { CertGetCertificateContextProperty(self.0, id, None, &mut size) }.ok()?;
        let mut data = vec![0u8; size as usize];
        // SAFETY: `data` holds `size` writable bytes.
        unsafe { CertGetCertificateContextProperty(self.0, id, Some(data.as_mut_ptr().cast()), &mut size) }.ok()?;
        data.truncate(size as usize);
        Some(data)
    }

    fn friendly_name(&self) -> Option<String> {
        let bytes = self.property(CERT_FRIENDLY_NAME_PROP_ID)?;
        let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        Some(String::from_utf16_lossy(&units[..end]))
    }

    /// The subject as Windows writes a package publisher: `CN=…, O=…, C=…`.
    fn subject(&self) -> String {
        // SAFETY: `pCertInfo` is valid for a valid context.
        let blob = unsafe { &(*self.context().pCertInfo).Subject };
        name_to_string(blob)
    }
}

fn name_type() -> CERT_STRING_TYPE {
    CERT_STRING_TYPE(CERT_X500_NAME_STR.0 | CERT_NAME_STR_REVERSE_FLAG)
}

fn name_to_string(blob: &CRYPT_INTEGER_BLOB) -> String {
    // SAFETY: size query, then a call with a buffer of that size.
    let len = unsafe { CertNameToStrW(X509_ASN_ENCODING, blob, name_type(), None) };
    let mut text = vec![0u16; len.max(1) as usize];
    // SAFETY: `text` has room for `len` characters including the NUL.
    let len = unsafe { CertNameToStrW(X509_ASN_ENCODING, blob, name_type(), Some(&mut text)) };
    String::from_utf16_lossy(&text[..(len as usize).saturating_sub(1)])
}

/// DER of a distinguished name, checked to read back exactly as `subject`.
fn encode_name(subject: &str) -> Result<Vec<u8>, ShellError> {
    let text = wide(subject);
    let mut size = 0u32;
    // SAFETY: size query with a NUL-terminated string.
    unsafe { CertStrToNameW(X509_ASN_ENCODING, PCWSTR(text.as_ptr()), name_type(), None, None, &mut size, None) }
        .context(|| format!("encoding the subject {subject:?}"))?;
    let mut der = vec![0u8; size as usize];
    // SAFETY: `der` has `size` writable bytes.
    unsafe {
        CertStrToNameW(
            X509_ASN_ENCODING,
            PCWSTR(text.as_ptr()),
            name_type(),
            None,
            Some(der.as_mut_ptr()),
            &mut size,
            None,
        )
    }
    .context(|| format!("encoding the subject {subject:?}"))?;
    der.truncate(size as usize);
    let blob = CRYPT_INTEGER_BLOB { cbData: der.len() as u32, pbData: der.as_mut_ptr() };
    let read_back = name_to_string(&blob);
    if read_back != subject {
        return Err(ShellError::Unavailable(format!(
            "the package publisher {subject:?} reads back as {read_back:?} once encoded; Windows would reject the signature"
        )));
    }
    Ok(der)
}

fn encode_object(struct_type: PCSTR, info: *const c_void) -> Result<Vec<u8>, ShellError> {
    let mut size = 0u32;
    // SAFETY: `info` points at the structure `struct_type` names; size query first.
    unsafe {
        CryptEncodeObjectEx(X509_ASN_ENCODING, struct_type, info, CRYPT_ENCODE_OBJECT_FLAGS(0), None, None, &mut size)
    }
    .context(|| "encoding a certificate extension".to_owned())?;
    let mut der = vec![0u8; size as usize];
    // SAFETY: `der` has `size` writable bytes.
    unsafe {
        CryptEncodeObjectEx(
            X509_ASN_ENCODING,
            struct_type,
            info,
            CRYPT_ENCODE_OBJECT_FLAGS(0),
            None,
            Some(der.as_mut_ptr().cast()),
            &mut size,
        )
    }
    .context(|| "encoding a certificate extension".to_owned())?;
    der.truncate(size as usize);
    Ok(der)
}

/// An NCrypt handle freed on drop.
struct NcryptObject(usize);

impl Drop for NcryptObject {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: a provider or key handle owned here, freed exactly once.
            let _ = unsafe { NCryptFreeObject(NCRYPT_HANDLE(self.0)) };
        }
    }
}

/// The signing key: persisted under a random name, because `SignerSignEx2` finds a key only
/// through its name, and deleted when dropped, whatever happened in between.
struct SigningKey {
    provider: NcryptObject,
    /// Zero once deleted.
    handle: usize,
    name: Vec<u16>,
    flags: NCRYPT_FLAGS,
}

impl SigningKey {
    fn create(scope: Scope) -> Result<SigningKey, ShellError> {
        Self::delete_leftovers(scope);
        let provider = Self::provider()?;
        let flags = Self::flags(scope);
        let name = wide(&format!("{KEY_PREFIX}{}", random_hex()));
        let mut key = NCRYPT_KEY_HANDLE::default();
        // SAFETY: valid provider, NUL-terminated name and out pointer. A name that already
        // exists fails instead of being overwritten (no NCRYPT_OVERWRITE_KEY_FLAG).
        unsafe {
            NCryptCreatePersistedKey(
                NCRYPT_PROV_HANDLE(provider.0),
                &mut key,
                BCRYPT_RSA_ALGORITHM,
                PCWSTR(name.as_ptr()),
                CERT_KEY_SPEC(0),
                flags | NCRYPT_SILENT_FLAG,
            )
        }
        .context(|| "creating the signing key".to_owned())?;
        // From here on, dropping `key` deletes whatever was created.
        let key = SigningKey { provider, handle: key.0, name, flags };
        let handle = NCRYPT_HANDLE(key.handle);
        // SAFETY: valid key handle; the property values are DWORDs as documented.
        unsafe {
            NCryptSetProperty(handle, NCRYPT_LENGTH_PROPERTY, &RSA_BITS.to_le_bytes(), NCRYPT_SILENT_FLAG)
                .context(|| "setting the key length".to_owned())?;
            NCryptSetProperty(handle, NCRYPT_EXPORT_POLICY_PROPERTY, &0u32.to_le_bytes(), NCRYPT_SILENT_FLAG)
                .context(|| "forbidding key export".to_owned())?;
            NCryptFinalizeKey(NCRYPT_KEY_HANDLE(key.handle), NCRYPT_SILENT_FLAG)
                .context(|| "generating the key".to_owned())?;
        }
        Ok(key)
    }

    /// Names of signing keys in `scope`'s key store: none, except while a signing runs or after
    /// a crash.
    fn leftovers(scope: Scope) -> Vec<String> {
        let Ok(provider) = Self::provider() else { return Vec::new() };
        let mut names = Vec::new();
        let mut state: *mut c_void = std::ptr::null_mut();
        loop {
            let mut entry: *mut NCryptKeyName = std::ptr::null_mut();
            // SAFETY: valid provider and out pointers; each entry is freed with NCryptFreeBuffer.
            let found = unsafe {
                NCryptEnumKeys(
                    NCRYPT_PROV_HANDLE(provider.0),
                    PCWSTR::null(),
                    &mut entry,
                    &mut state,
                    Self::flags(scope) | NCRYPT_SILENT_FLAG,
                )
            };
            if found.is_err() || entry.is_null() {
                break;
            }
            // SAFETY: a valid NCryptKeyName from the call above.
            let name = unsafe { (*entry).pszName.to_string() }.unwrap_or_default();
            // SAFETY: allocated by NCryptEnumKeys.
            let _ = unsafe { NCryptFreeBuffer(entry.cast()) };
            if name.starts_with(KEY_PREFIX) {
                names.push(name);
            }
        }
        if !state.is_null() {
            // SAFETY: the enumeration state from NCryptEnumKeys.
            let _ = unsafe { NCryptFreeBuffer(state) };
        }
        names
    }

    /// Deletes keys a crashed earlier install left behind (it could not run `Drop`).
    fn delete_leftovers(scope: Scope) {
        let Ok(provider) = Self::provider() else { return };
        for name in Self::leftovers(scope) {
            let name = wide(&name);
            let mut key = NCRYPT_KEY_HANDLE::default();
            // SAFETY: valid provider, name and out pointer; deleting frees the handle.
            unsafe {
                if NCryptOpenKey(
                    NCRYPT_PROV_HANDLE(provider.0),
                    &mut key,
                    PCWSTR(name.as_ptr()),
                    CERT_KEY_SPEC(0),
                    Self::flags(scope) | NCRYPT_SILENT_FLAG,
                )
                .is_ok()
                {
                    let _ = NCryptDeleteKey(key, NCRYPT_SILENT_FLAG.0);
                }
            }
        }
    }

    fn provider() -> Result<NcryptObject, ShellError> {
        let mut provider = NCRYPT_PROV_HANDLE::default();
        // SAFETY: valid out pointer.
        unsafe { NCryptOpenStorageProvider(&mut provider, MS_KEY_STORAGE_PROVIDER, 0) }
            .context(|| "opening the Microsoft Software Key Storage Provider".to_owned())?;
        Ok(NcryptObject(provider.0))
    }

    fn flags(scope: Scope) -> NCRYPT_FLAGS {
        match scope {
            Scope::User => NCRYPT_FLAGS(0),
            Scope::Machine => NCRYPT_MACHINE_KEY_FLAG,
        }
    }

    /// Where `SignerSignEx2` finds the key.
    fn provider_info(&mut self) -> CRYPT_KEY_PROV_INFO {
        CRYPT_KEY_PROV_INFO {
            pwszContainerName: PWSTR(self.name.as_mut_ptr()),
            pwszProvName: PWSTR(MS_KEY_STORAGE_PROVIDER.0.cast_mut()),
            dwProvType: 0,
            dwFlags: CRYPT_KEY_FLAGS(if self.flags == NCRYPT_MACHINE_KEY_FLAG { CRYPT_MACHINE_KEYSET.0 } else { 0 }),
            cProvParam: 0,
            rgProvParam: std::ptr::null_mut(),
            dwKeySpec: 0,
        }
    }

    /// Deletes the key and checks that it is gone.
    fn delete(mut self) -> Result<(), ShellError> {
        let handle = std::mem::take(&mut self.handle);
        // SAFETY: the key handle is owned here; NCryptDeleteKey also frees it.
        unsafe { NCryptDeleteKey(NCRYPT_KEY_HANDLE(handle), NCRYPT_SILENT_FLAG.0) }
            .context(|| "deleting the signing key".to_owned())?;
        let mut again = NCRYPT_KEY_HANDLE::default();
        // SAFETY: valid provider, name and out pointer.
        let reopened = unsafe {
            NCryptOpenKey(
                NCRYPT_PROV_HANDLE(self.provider.0),
                &mut again,
                PCWSTR(self.name.as_ptr()),
                CERT_KEY_SPEC(0),
                self.flags | NCRYPT_SILENT_FLAG,
            )
        };
        if reopened.is_ok() {
            // SAFETY: the handle just opened; deleting it is the point.
            let _ = unsafe { NCryptDeleteKey(again, NCRYPT_SILENT_FLAG.0) };
            return Err(ShellError::Unavailable("the signing key could still be opened after deletion".to_owned()));
        }
        Ok(())
    }
}

impl Drop for SigningKey {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: the key handle is owned here; NCryptDeleteKey also frees it.
            let _ = unsafe { NCryptDeleteKey(NCRYPT_KEY_HANDLE(self.handle), NCRYPT_SILENT_FLAG.0) };
        }
    }
}

/// The self-signed certificate and the key that signs with it.
struct SigningCertificate {
    context: Certificate,
    key: SigningKey,
}

impl SigningCertificate {
    fn create(subject: &str, scope: Scope) -> Result<SigningCertificate, ShellError> {
        let mut key = SigningKey::create(scope)?;
        let mut name = encode_name(subject)?;
        let name_blob = CRYPT_INTEGER_BLOB { cbData: name.len() as u32, pbData: name.as_mut_ptr() };

        let mut key_usage_bits = [0x80u8]; // digitalSignature
        let key_usage = CRYPT_BIT_BLOB { cbData: 1, pbData: key_usage_bits.as_mut_ptr(), cUnusedBits: 7 };
        let mut key_usage = encode_object(X509_KEY_USAGE, (&key_usage as *const CRYPT_BIT_BLOB).cast())?;
        let mut code_signing = [PSTR(szOID_PKIX_KP_CODE_SIGNING.0.cast_mut())];
        let usage = CTL_USAGE { cUsageIdentifier: 1, rgpszUsageIdentifier: code_signing.as_mut_ptr() };
        let mut usage = encode_object(X509_ENHANCED_KEY_USAGE, (&usage as *const CTL_USAGE).cast())?;
        let constraints = CERT_BASIC_CONSTRAINTS2_INFO {
            fCA: false.into(),
            fPathLenConstraint: false.into(),
            dwPathLenConstraint: 0,
        };
        let mut constraints =
            encode_object(X509_BASIC_CONSTRAINTS2, (&constraints as *const CERT_BASIC_CONSTRAINTS2_INFO).cast())?;
        let extension = |oid: PCSTR, critical: bool, der: &mut Vec<u8>| CERT_EXTENSION {
            pszObjId: PSTR(oid.0.cast_mut()),
            fCritical: critical.into(),
            Value: CRYPT_INTEGER_BLOB { cbData: der.len() as u32, pbData: der.as_mut_ptr() },
        };
        let mut extensions = [
            extension(szOID_KEY_USAGE, true, &mut key_usage),
            extension(szOID_ENHANCED_KEY_USAGE, false, &mut usage),
            extension(szOID_BASIC_CONSTRAINTS2, true, &mut constraints),
        ];
        let extensions = CERT_EXTENSIONS { cExtension: extensions.len() as u32, rgExtension: extensions.as_mut_ptr() };
        let algorithm = CRYPT_ALGORITHM_IDENTIFIER {
            pszObjId: PSTR(szOID_RSA_SHA256RSA.0.cast_mut()),
            Parameters: CRYPT_INTEGER_BLOB::default(),
        };
        let not_before = a_day_ago()?;

        // SAFETY: every pointer refers to a live local. NO_KEY_INFO: the key's location is set
        // below as a property that is never persisted.
        let context = unsafe {
            CertCreateSelfSignCertificate(
                Some(HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(key.handle)),
                &name_blob,
                CERT_CREATE_SELFSIGN_NO_KEY_INFO,
                None,
                Some(&algorithm),
                Some(&not_before),
                Some(&NOT_AFTER),
                Some(&extensions),
            )
        };
        if context.is_null() {
            return Err(last_error("CertCreateSelfSignCertificate"));
        }
        let context = Certificate(context);
        let info = key.provider_info();
        // SAFETY: `info` points at live strings; the property is copied into the context.
        unsafe {
            CertSetCertificateContextProperty(
                context.0,
                CERT_KEY_PROV_INFO_PROP_ID,
                CERT_SET_PROPERTY_INHIBIT_PERSIST_FLAG,
                Some((&info as *const CRYPT_KEY_PROV_INFO).cast()),
            )
        }
        .context(|| "attaching the signing key to the certificate".to_owned())?;
        Ok(SigningCertificate { context, key })
    }

    /// Deletes the key and returns the encoded public certificate.
    fn destroy_key(self) -> Result<Vec<u8>, ShellError> {
        let encoded = self.context.encoded();
        drop(self.context);
        self.key.delete()?;
        Ok(encoded)
    }
}

fn a_day_ago() -> Result<SYSTEMTIME, ShellError> {
    // SAFETY: plain time conversions on locals.
    unsafe {
        let now = GetSystemTime();
        let mut file_time = FILETIME::default();
        SystemTimeToFileTime(&now, &mut file_time).context(|| "reading the clock".to_owned())?;
        let ticks = (u64::from(file_time.dwHighDateTime) << 32 | u64::from(file_time.dwLowDateTime))
            .saturating_sub(24 * 3600 * 10_000_000);
        let earlier = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
        let mut time = SYSTEMTIME::default();
        FileTimeToSystemTime(&earlier, &mut time).context(|| "reading the clock".to_owned())?;
        Ok(time)
    }
}

fn last_error(what: &str) -> ShellError {
    // SAFETY: reads this thread's last error.
    let code = unsafe { GetLastError() };
    ShellError::os(what.to_owned(), &windows_core::Error::from(code.to_hresult()))
}

/// The certificate that gets trusted: a fresh context made from the encoded bytes alone, checked
/// to carry no key, and checked not to be in any `My` store.
fn verified_public_certificate(encoded: &[u8]) -> Result<Certificate, ShellError> {
    // SAFETY: `encoded` is a DER certificate.
    let context = unsafe { CertCreateCertificateContext(X509_ASN_ENCODING, encoded) };
    if context.is_null() {
        return Err(last_error("reading back the certificate"));
    }
    let certificate = Certificate(context);
    for id in [CERT_KEY_PROV_INFO_PROP_ID, CERT_KEY_CONTEXT_PROP_ID, CERT_NCRYPT_KEY_HANDLE_PROP_ID] {
        if certificate.property(id).is_some() {
            return Err(ShellError::Unavailable(format!(
                "the certificate still refers to its private key (property {id})"
            )));
        }
    }
    let hash = sha1(&certificate)?;
    for (location, store) in
        [(CERT_SYSTEM_STORE_CURRENT_USER, r"CurrentUser\My"), (CERT_SYSTEM_STORE_LOCAL_MACHINE, r"LocalMachine\My")]
    {
        if let Some(my) = Store::open_existing(CERT_STORE_PROV_SYSTEM_W, location, "My")?
            && my.find(&hash).is_some()
        {
            return Err(ShellError::Unavailable(format!("the signing certificate is in {store}")));
        }
    }
    Ok(certificate)
}

fn sha1(certificate: &Certificate) -> Result<Vec<u8>, ShellError> {
    certificate
        .property(CERT_SHA1_HASH_PROP_ID)
        .ok_or_else(|| ShellError::Unavailable("the certificate has no SHA-1 hash".to_owned()))
}

fn thumbprint(certificate: &Certificate) -> Result<String, ShellError> {
    Ok(sha1(certificate)?.iter().map(|b| format!("{b:02X}")).collect())
}

fn parse_thumbprint(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.len() != 40 || !text.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    (0..20).map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()).collect()
}

// -------------------------------------------------------------------------------------------
// Signing

/// `SIGNER_SIGN_EX2_PARAMS` from the "How to programmatically sign an app package" sample; no
/// SDK header declares it.
#[repr(C)]
struct SignerSignEx2Params {
    flags: u32,
    subject_info: *const SIGNER_SUBJECT_INFO,
    signing_cert: *const SIGNER_CERT,
    signature_info: *const SIGNER_SIGNATURE_INFO,
    provider_info: *const SIGNER_PROVIDER_INFO,
    timestamp_flags: u32,
    algorithm_oid: PCSTR,
    timestamp_url: PCWSTR,
    crypt_attrs: *const c_void,
    sip_data: *const c_void,
    signer_context: *mut *mut SIGNER_CONTEXT,
    crypto_policy: *const c_void,
    reserved: *const c_void,
}

/// `APPX_SIP_CLIENT_DATA`: the Appx SIP reads the parameters from here and leaves state behind
/// that the caller releases.
#[repr(C)]
struct AppxSipClientData {
    signer_params: *const SignerSignEx2Params,
    appx_sip_state: *mut c_void,
}

type SignerSignEx2 = unsafe extern "system" fn(
    u32,
    *const SIGNER_SUBJECT_INFO,
    *const SIGNER_CERT,
    *const SIGNER_SIGNATURE_INFO,
    *const SIGNER_PROVIDER_INFO,
    u32,
    PCSTR,
    PCWSTR,
    *const c_void,
    *const c_void,
    *mut *mut SIGNER_CONTEXT,
    *const c_void,
    *const c_void,
) -> HRESULT;

/// Signs the package at `path` in place with `certificate`'s key (`SignerSignEx2`, loaded from
/// System32 only, so a planted `MSSign32.dll` next to lighter.exe is never used).
fn sign_package(path: &Path, certificate: &Certificate) -> Result<(), ShellError> {
    // SAFETY: loads a system DLL by name from System32 only.
    let module = unsafe { LoadLibraryExW(w!("mssign32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .context(|| "loading MSSign32.dll".to_owned())?;
    // SAFETY: `module` is loaded; the export has the documented SignerSignEx2 signature.
    let result = unsafe { GetProcAddress(module, s!("SignerSignEx2")) }
        .map(|f| unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, SignerSignEx2>(f) })
        .ok_or_else(|| ShellError::Unavailable("MSSign32.dll has no SignerSignEx2".to_owned()))
        .and_then(|sign| call_signer(sign, path, certificate));
    // SAFETY: balances LoadLibraryExW above.
    let _ = unsafe { FreeLibrary(module) };
    result
}

fn call_signer(sign: SignerSignEx2, path: &Path, certificate: &Certificate) -> Result<(), ShellError> {
    let file_name = wide_os(path.as_os_str());
    let mut file_info = SIGNER_FILE_INFO {
        cbSize: size_of::<SIGNER_FILE_INFO>() as u32,
        pwszFileName: PCWSTR(file_name.as_ptr()),
        ..Default::default()
    };
    let mut index = 0u32;
    let subject = SIGNER_SUBJECT_INFO {
        cbSize: size_of::<SIGNER_SUBJECT_INFO>() as u32,
        pdwIndex: &mut index,
        dwSubjectChoice: SIGNER_SUBJECT_FILE,
        Anonymous: SIGNER_SUBJECT_INFO_0 { pSignerFileInfo: &mut file_info },
    };
    let mut store_info = SIGNER_CERT_STORE_INFO {
        cbSize: size_of::<SIGNER_CERT_STORE_INFO>() as u32,
        pSigningCert: certificate.0,
        dwCertPolicy: SIGNER_CERT_POLICY_CHAIN,
        hCertStore: HCERTSTORE::default(),
    };
    let signer_cert = SIGNER_CERT {
        cbSize: size_of::<SIGNER_CERT>() as u32,
        dwCertChoice: SIGNER_CERT_STORE,
        Anonymous: SIGNER_CERT_0 { pCertStoreInfo: &mut store_info },
        ..Default::default()
    };
    let signature = SIGNER_SIGNATURE_INFO {
        cbSize: size_of::<SIGNER_SIGNATURE_INFO>() as u32,
        algidHash: CALG_SHA_256,
        dwAttrChoice: SIGNER_NO_ATTR,
        ..Default::default()
    };
    let mut params = SignerSignEx2Params {
        flags: 0,
        subject_info: &subject,
        signing_cert: &signer_cert,
        signature_info: &signature,
        provider_info: std::ptr::null(),
        timestamp_flags: 0,
        algorithm_oid: PCSTR::null(),
        timestamp_url: PCWSTR::null(),
        crypt_attrs: std::ptr::null(),
        sip_data: std::ptr::null(),
        signer_context: std::ptr::null_mut(),
        crypto_policy: std::ptr::null(),
        reserved: std::ptr::null(),
    };
    let mut sip = AppxSipClientData { signer_params: &params, appx_sip_state: std::ptr::null_mut() };
    params.sip_data = (&mut sip as *mut AppxSipClientData).cast();
    sip.signer_params = &params;
    // SAFETY: every structure is live for the call and laid out as SignerSignEx2 expects.
    let hr = unsafe {
        sign(
            params.flags,
            params.subject_info,
            params.signing_cert,
            params.signature_info,
            params.provider_info,
            params.timestamp_flags,
            params.algorithm_oid,
            params.timestamp_url,
            params.crypt_attrs,
            params.sip_data,
            params.signer_context,
            params.crypto_policy,
            params.reserved,
        )
    };
    if !sip.appx_sip_state.is_null() {
        // SAFETY: the SIP hands over one reference to an IUnknown, released here.
        drop(unsafe { IUnknown::from_raw(sip.appx_sip_state) });
    }
    hr.ok().context(|| format!("SignerSignEx2 on {}", path.display()))
}

// -------------------------------------------------------------------------------------------
// Certificate stores

struct Store(HCERTSTORE);

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: the store handle is owned here and closed once.
        let _ = unsafe { CertCloseStore(Some(self.0), 0) };
    }
}

impl Store {
    fn open(provider: PCSTR, location: u32, name: &str, flags: CERT_OPEN_STORE_FLAGS) -> windows_core::Result<Store> {
        let name = wide(name);
        // SAFETY: a system store opened by NUL-terminated name.
        let store = unsafe {
            CertOpenStore(
                provider,
                CERT_QUERY_ENCODING_TYPE(0),
                None,
                CERT_OPEN_STORE_FLAGS(location | flags.0),
                Some(name.as_ptr().cast()),
            )
        }?;
        Ok(Store(store))
    }

    /// Read-only; `None` when the store does not exist.
    fn open_existing(provider: PCSTR, location: u32, name: &str) -> Result<Option<Store>, ShellError> {
        match Store::open(provider, location, name, CERT_STORE_READONLY_FLAG | CERT_STORE_OPEN_EXISTING_FLAG) {
            Ok(store) => Ok(Some(store)),
            // ERROR_FILE_NOT_FOUND: nobody ever created this store.
            Err(e) if e.code().0 as u32 == 0x8007_0002 => Ok(None),
            Err(e) => Err(ShellError::os(format!("opening the {name} certificate store"), &e)),
        }
    }

    fn trusted_people(scope: Scope, writable: bool) -> Result<Option<Store>, ShellError> {
        // Use the scope's physical registry store so logical CurrentUser does not inherit
        // LocalMachine\TrustedPeople entries or see read-only machine certs during removal.
        if writable {
            return Store::open(
                CERT_STORE_PROV_SYSTEM_REGISTRY_W,
                scope.store_location(),
                "TrustedPeople",
                CERT_OPEN_STORE_FLAGS(0),
            )
            .map(Some)
            .context(|| format!("opening {}", scope.trust_store()));
        }
        Store::open_existing(CERT_STORE_PROV_SYSTEM_REGISTRY_W, scope.store_location(), "TrustedPeople")
    }

    fn find(&self, sha1: &[u8]) -> Option<Certificate> {
        let blob = CRYPT_INTEGER_BLOB { cbData: sha1.len() as u32, pbData: sha1.as_ptr().cast_mut() };
        // SAFETY: a lookup by hash in a valid store; the result is owned by the caller.
        let found = unsafe {
            CertFindCertificateInStore(
                self.0,
                X509_ASN_ENCODING,
                0,
                CERT_FIND_SHA1_HASH,
                Some((&blob as *const CRYPT_INTEGER_BLOB).cast()),
                None,
            )
        };
        (!found.is_null()).then_some(Certificate(found))
    }

    /// Every certificate in the store, as owned contexts.
    fn certificates(&self) -> Vec<Certificate> {
        let mut all = Vec::new();
        let mut previous: *const CERT_CONTEXT = std::ptr::null();
        loop {
            // SAFETY: enumeration frees `previous` and returns the next context (or null).
            let next = unsafe { CertEnumCertificatesInStore(self.0, (!previous.is_null()).then_some(previous)) };
            if next.is_null() {
                break;
            }
            // SAFETY: keeps an independent reference to each certificate.
            all.push(Certificate(unsafe { CertDuplicateCertificateContext(Some(next)) }));
            previous = next;
        }
        all
    }
}

fn trust(scope: Scope, certificate: &Certificate) -> Result<(), ShellError> {
    let marker = wide(MARKER);
    let name =
        CRYPT_INTEGER_BLOB { cbData: (marker.len() * 2) as u32, pbData: marker.as_ptr().cast::<u8>().cast_mut() };
    // SAFETY: sets the friendly name (UTF-16 with its NUL) on our own context.
    unsafe {
        CertSetCertificateContextProperty(
            certificate.0,
            CERT_FRIENDLY_NAME_PROP_ID,
            0,
            Some((&name as *const CRYPT_INTEGER_BLOB).cast()),
        )
    }
    .context(|| "naming the certificate".to_owned())?;
    let store = Store::trusted_people(scope, true)?
        .ok_or_else(|| ShellError::Unavailable(format!("no {} store", scope.trust_store())))?;
    // SAFETY: adds a copy of the context (with its friendly name) to the store.
    unsafe { CertAddCertificateContextToStore(Some(store.0), certificate.0, CERT_STORE_ADD_NEW, None) }
        .context(|| format!("adding the certificate to {}", scope.trust_store()))
}

/// A certificate `lighter shell install` trusted, as found in the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedCertificate {
    pub thumbprint: String,
    pub subject: String,
    pub store: &'static str,
}

/// Certificates in `scope`'s `TrustedPeople` that carry [`MARKER`] or one of `thumbprints`.
pub(crate) fn trusted_certificates(
    scope: Scope,
    thumbprints: &[String],
) -> Result<Vec<TrustedCertificate>, ShellError> {
    let Some(store) = Store::trusted_people(scope, false)? else { return Ok(Vec::new()) };
    let mut found = Vec::new();
    for certificate in store.certificates() {
        let thumbprint = thumbprint(&certificate)?;
        let recorded = thumbprints.iter().any(|t| t.eq_ignore_ascii_case(&thumbprint));
        if recorded || certificate.friendly_name().as_deref() == Some(MARKER) {
            found.push(TrustedCertificate { thumbprint, subject: certificate.subject(), store: scope.trust_store() });
        }
    }
    Ok(found)
}

/// Removes from `scope`'s `TrustedPeople` the certificates with the recorded `thumbprints`, and
/// every certificate with the [`MARKER`] friendly name whose subject is one of `publishers`
/// (which covers a lost state record). Returns the thumbprints removed.
pub(crate) fn remove_certificates(
    scope: Scope,
    thumbprints: &[String],
    publishers: &[String],
) -> Result<Vec<String>, ShellError> {
    let Some(store) = Store::trusted_people(scope, false)? else { return Ok(Vec::new()) };
    let mut doomed = Vec::new();
    for certificate in store.certificates() {
        let thumbprint = thumbprint(&certificate)?;
        let recorded = thumbprints.iter().any(|t| t.eq_ignore_ascii_case(&thumbprint));
        let marked = certificate.friendly_name().as_deref() == Some(MARKER)
            && publishers.iter().any(|p| *p == certificate.subject());
        if recorded || marked {
            doomed.push(thumbprint);
        }
    }
    drop(store);
    if doomed.is_empty() {
        return Ok(doomed);
    }
    let store = Store::trusted_people(scope, true)?
        .ok_or_else(|| ShellError::Unavailable(format!("no {} store", scope.trust_store())))?;
    let mut removed = Vec::new();
    for thumbprint in doomed {
        let Some(hash) = parse_thumbprint(&thumbprint) else { continue };
        if let Some(certificate) = store.find(&hash) {
            let context = certificate.0;
            std::mem::forget(certificate);
            // SAFETY: CertDeleteCertificateFromStore takes ownership of (and frees) the context.
            unsafe { CertDeleteCertificateFromStore(context) }
                .context(|| format!("removing certificate {thumbprint} from {}", scope.trust_store()))?;
            removed.push(thumbprint);
        }
    }
    Ok(removed)
}

// -------------------------------------------------------------------------------------------
// Who runs this, and who can change the install directory

/// An owned SID.
struct Sid(Vec<u8>);

impl Sid {
    fn psid(&self) -> PSID {
        PSID(self.0.as_ptr().cast_mut().cast())
    }

    fn from_string(text: &str) -> Option<Sid> {
        let mut sid = PSID::default();
        let text = wide(text);
        // SAFETY: converts a NUL-terminated SID string; the result is LocalFree'd below.
        unsafe { windows::Win32::Security::Authorization::ConvertStringSidToSidW(PCWSTR(text.as_ptr()), &mut sid) }
            .ok()?;
        let owned = copy_sid(sid);
        // SAFETY: allocated by ConvertStringSidToSidW.
        unsafe { LocalFree(Some(HLOCAL(sid.0))) };
        Some(owned)
    }

    fn well_known(kind: windows::Win32::Security::WELL_KNOWN_SID_TYPE) -> Option<Sid> {
        let mut size = 68u32; // SECURITY_MAX_SID_SIZE
        let mut buffer = vec![0u8; size as usize];
        // SAFETY: `buffer` has `size` writable bytes.
        unsafe { CreateWellKnownSid(kind, None, Some(PSID(buffer.as_mut_ptr().cast())), &mut size) }.ok()?;
        buffer.truncate(size as usize);
        Some(Sid(buffer))
    }

    fn equals(&self, other: PSID) -> bool {
        // SAFETY: both SIDs are valid for the call.
        unsafe { EqualSid(self.psid(), other) }.is_ok()
    }
}

fn copy_sid(sid: PSID) -> Sid {
    // SAFETY: `sid` is a valid SID of GetLengthSid bytes.
    let len = unsafe { GetLengthSid(sid) } as usize;
    // SAFETY: as above.
    Sid(unsafe { std::slice::from_raw_parts(sid.0 as *const u8, len) }.to_vec())
}

fn current_user_sid() -> Option<Sid> {
    let mut token = windows::Win32::Foundation::HANDLE::default();
    // SAFETY: pseudo handle of this process; the token is closed below.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    let mut buffer = vec![0u64; 64];
    let mut needed = 0u32;
    // SAFETY: 512 aligned bytes, enough for TOKEN_USER with any SID.
    let queried = unsafe { GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), 512, &mut needed) };
    // SAFETY: closes the token opened above.
    let _ = unsafe { windows::Win32::Foundation::CloseHandle(token) };
    queried.ok()?;
    // SAFETY: filled by GetTokenInformation(TokenUser).
    let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
    Some(copy_sid(user.User.Sid))
}

/// Whether this process runs with administrator rights (an elevated administrator, or SYSTEM).
pub fn is_administrator() -> bool {
    let Some(admins) = Sid::well_known(WinBuiltinAdministratorsSid) else { return false };
    let mut member = windows_core::BOOL(0);
    // SAFETY: checks the effective (impersonation or primary) token against a valid SID.
    unsafe { CheckTokenMembership(None, admins.psid(), &mut member) }.is_ok() && member.as_bool()
}

/// Whether this process runs as LocalSystem (an MSI custom action without impersonation, or
/// Group Policy software installation at boot).
pub fn is_local_system() -> bool {
    // SAFETY: a valid SID from the token.
    current_user_sid().is_some_and(|sid| unsafe { IsWellKnownSid(sid.psid(), WinLocalSystemSid) }.as_bool())
}

/// An object's owner and DACL.
struct Security {
    descriptor: PSECURITY_DESCRIPTOR,
    owner: PSID,
    dacl: *mut ACL,
}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: allocated by GetNamedSecurityInfoW.
        unsafe { LocalFree(Some(HLOCAL(self.descriptor.0))) };
    }
}

fn security_of(path: &Path) -> Result<Security, ShellError> {
    let name = wide_os(path.as_os_str());
    let mut security =
        Security { descriptor: PSECURITY_DESCRIPTOR::default(), owner: PSID::default(), dacl: std::ptr::null_mut() };
    // SAFETY: valid NUL-terminated path and out pointers; the descriptor is freed on drop.
    let status: WIN32_ERROR = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut security.owner),
            None,
            Some(&mut security.dacl),
            None,
            &mut security.descriptor,
        )
    };
    status.ok().context(|| format!("reading the permissions of {}", path.display()))?;
    Ok(security)
}

fn account_name(sid: PSID) -> String {
    let (mut name_len, mut domain_len) = (256u32, 256u32);
    let (mut name, mut domain) = (vec![0u16; 256], vec![0u16; 256]);
    let mut use_ = SID_NAME_USE::default();
    // SAFETY: buffers of the given sizes.
    let found = unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            sid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut use_,
        )
    };
    if found.is_ok() {
        let name = String::from_utf16_lossy(&name[..name_len as usize]);
        let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
        return if domain.is_empty() { name } else { format!(r"{domain}\{name}") };
    }
    let mut text = PWSTR::null();
    // SAFETY: valid SID; the string is LocalFree'd below.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) }.is_ok() {
        // SAFETY: NUL-terminated string from the call above.
        let value = unsafe { text.to_string() }.unwrap_or_default();
        // SAFETY: allocated by ConvertSidToStringSidW.
        unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
        return value;
    }
    "an unknown account".to_owned()
}

/// Rights that let someone change what a path holds.
mod rights {
    pub(super) const ADD_FILE_OR_WRITE_DATA: u32 = 0x0002;
    pub(super) const ADD_SUBDIRECTORY_OR_APPEND: u32 = 0x0004;
    pub(super) const DELETE_CHILD: u32 = 0x0040;
    pub(super) const DELETE: u32 = 0x0001_0000;
    pub(super) const WRITE_DAC: u32 = 0x0004_0000;
    pub(super) const WRITE_OWNER: u32 = 0x0008_0000;
    pub(super) const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
    pub(super) const GENERIC_ALL: u32 = 0x1000_0000;
    pub(super) const GENERIC_WRITE: u32 = 0x4000_0000;
    /// For the install directory and the files Lighter loads from it.
    pub(super) const CONTENT: u32 = ADD_FILE_OR_WRITE_DATA
        | ADD_SUBDIRECTORY_OR_APPEND
        | DELETE_CHILD
        | DELETE
        | WRITE_DAC
        | WRITE_OWNER
        | MAXIMUM_ALLOWED
        | GENERIC_ALL
        | GENERIC_WRITE;
    /// For the folders above it: enough to move the install directory away and put another in
    /// its place.
    pub(super) const REPLACE: u32 = DELETE_CHILD | DELETE | WRITE_DAC | WRITE_OWNER | MAXIMUM_ALLOWED | GENERIC_ALL;
}

struct Trusted {
    sids: Vec<Sid>,
    owner_rights: Sid,
    creators: Vec<Sid>,
}

impl Trusted {
    fn new() -> Trusted {
        let mut sids: Vec<Sid> =
            [WinLocalSystemSid, WinBuiltinAdministratorsSid].into_iter().filter_map(Sid::well_known).collect();
        sids.extend(Sid::from_string(TRUSTED_INSTALLER_SID));
        // An administrator's own account is as trusted as the Administrators group.
        if is_administrator()
            && let Some(user) = current_user_sid()
        {
            sids.push(user);
        }
        Trusted {
            sids,
            owner_rights: Sid::from_string(OWNER_RIGHTS_SID).unwrap_or(Sid(Vec::new())),
            creators: CREATOR_SIDS.iter().filter_map(|s| Sid::from_string(s)).collect(),
        }
    }

    fn contains(&self, sid: PSID) -> bool {
        self.sids.iter().any(|t| t.equals(sid))
    }
}

/// Who other than SYSTEM, Administrators and TrustedInstaller can change `path` through
/// `mask`, if anyone.
fn untrusted_writer(path: &Path, mask: u32, trusted: &Trusted) -> Result<Option<String>, ShellError> {
    let security = security_of(path)?;
    let shown = path.display();
    let owner_trusted = !security.owner.is_invalid() && trusted.contains(security.owner);
    if !owner_trusted {
        return Ok(Some(format!("{} owns {shown}", account_name(security.owner))));
    }
    if security.dacl.is_null() {
        return Ok(Some(format!("everyone can change {shown} (it has no access list)")));
    }
    // SAFETY: a valid ACL from GetNamedSecurityInfoW.
    let count = unsafe { (*security.dacl).AceCount };
    for index in 0..u32::from(count) {
        let mut ace: *mut c_void = std::ptr::null_mut();
        // SAFETY: `index` is below AceCount.
        unsafe { GetAce(security.dacl, index, &mut ace) }.context(|| format!("reading the permissions of {shown}"))?;
        // SAFETY: every ACE starts with an ACE_HEADER.
        let header = unsafe { &*(ace as *const ACE_HEADER) };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0 {
            continue;
        }
        let allows = match u32::from(header.AceType) {
            // ACCESS_ALLOWED_ACE_TYPE, ACCESS_ALLOWED_CALLBACK_ACE_TYPE: header, mask, SID.
            0 | 9 => true,
            // Object ACEs (directory services only) are not expected on files; treat them as
            // granting, which errs on the side of refusing.
            5 | 0xB | 0xC => return Ok(Some(format!("{shown} has an access rule this check does not understand"))),
            _ => false,
        };
        if !allows {
            continue;
        }
        // SAFETY: allowed (and callback) ACEs share ACCESS_ALLOWED_ACE's layout.
        let allowed = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
        if allowed.Mask & mask == 0 {
            continue;
        }
        let sid = PSID((&allowed.SidStart as *const u32).cast_mut().cast());
        if trusted.contains(sid) || trusted.owner_rights.equals(sid) || trusted.creators.iter().any(|c| c.equals(sid)) {
            continue;
        }
        return Ok(Some(format!("{} can change {shown}", account_name(sid))));
    }
    Ok(None)
}

/// Why `dir` is not safe to provision for every account, if it is not: someone other than
/// SYSTEM, Administrators or TrustedInstaller can change the directory or `files` in it, or can
/// replace the directory by renaming a folder above it. A provisioned package loads the
/// directory's DLL into every user's Explorer.
pub(crate) fn writable_by_non_administrators(dir: &Path, files: &[&Path]) -> Result<Option<String>, ShellError> {
    let trusted = Trusted::new();
    if let Some(who) = untrusted_writer(dir, rights::CONTENT, &trusted)? {
        return Ok(Some(who));
    }
    for file in files.iter().filter(|f| f.exists()) {
        if let Some(who) = untrusted_writer(file, rights::CONTENT, &trusted)? {
            return Ok(Some(who));
        }
    }
    for ancestor in dir.ancestors().skip(1) {
        if let Some(who) = untrusted_writer(ancestor, rights::REPLACE, &trusted)? {
            return Ok(Some(who));
        }
    }
    Ok(None)
}

/// Creates `dir` (one level) so that only SYSTEM and administrators can change it, or checks
/// that an existing one is like that. For files SYSTEM writes in `%ProgramData%`, where any user
/// can create a folder first and fill it with links.
pub(crate) fn administrator_only_dir(dir: &Path) -> Result<(), ShellError> {
    if !dir.exists() {
        // Protected: SYSTEM and Administrators full control, Users read; nothing inherited.
        let sddl = wide("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FR;;;BU)");
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: NUL-terminated SDDL; the descriptor is LocalAlloc'd and freed below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .context(|| "building an access list".to_owned())?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let path = wide_os(dir.as_os_str());
        // SAFETY: NUL-terminated path and a valid descriptor.
        let created = unsafe { CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes)) };
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
        // Someone may have created it in between; the check below decides.
        if let Err(e) = created
            && !dir.exists()
        {
            return Err(ShellError::os(format!("creating {}", dir.display()), &e));
        }
    }
    let trusted = Trusted::new();
    match untrusted_writer(dir, rights::CONTENT, &trusted)? {
        Some(who) => Err(ShellError::Unavailable(format!("not writing to {}: {who}", dir.display()))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbprints_round_trip() {
        let hash: Vec<u8> = (0u8..20).collect();
        let text: String = hash.iter().map(|b| format!("{b:02X}")).collect();
        assert_eq!(parse_thumbprint(&text), Some(hash.clone()));
        assert_eq!(parse_thumbprint(&text.to_lowercase()), Some(hash));
        assert_eq!(parse_thumbprint("12"), None);
        assert_eq!(parse_thumbprint(&"G".repeat(40)), None);
    }

    #[test]
    fn registry_store_does_not_inherit_machine_store() {
        assert!(
            Store::open_existing(
                CERT_STORE_PROV_SYSTEM_REGISTRY_W,
                CERT_SYSTEM_STORE_CURRENT_USER,
                "LighterMissingTestStore",
            )
            .unwrap()
            .is_none()
        );
        let logical_cu_count = Store::open_existing(CERT_STORE_PROV_SYSTEM_W, CERT_SYSTEM_STORE_CURRENT_USER, "Root")
            .unwrap()
            .map_or(0, |s| s.certificates().len());
        let physical_cu_count =
            Store::open_existing(CERT_STORE_PROV_SYSTEM_REGISTRY_W, CERT_SYSTEM_STORE_CURRENT_USER, "Root")
                .unwrap()
                .map_or(0, |s| s.certificates().len());
        let physical_lm_count =
            Store::open_existing(CERT_STORE_PROV_SYSTEM_REGISTRY_W, CERT_SYSTEM_STORE_LOCAL_MACHINE, "Root")
                .unwrap()
                .map_or(0, |s| s.certificates().len());
        if physical_lm_count > 0 {
            assert!(
                physical_cu_count < logical_cu_count,
                "expected physical CurrentUser store ({physical_cu_count}) to exclude machine certs from logical store ({logical_cu_count})"
            );
        }
    }

    #[test]
    fn subjects_encode_and_read_back() {
        assert!(encode_name("CN=The Lighter Authors").is_ok());
        assert!(encode_name("CN=Lighter Test, O=Lighter, C=US").is_ok());
        assert!(encode_name("CN=\"Lighter, Inc.\", O=Lighter, C=US").is_ok());
        // Spaces around values are not how Windows writes a subject.
        assert!(encode_name("CN = Lighter").is_err());
    }

    #[test]
    fn copies_are_verified() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.msix");
        fs::write(&source, b"package bytes").unwrap();
        let dest = dir.path().join("b.msix");
        copy_verified(&source, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"package bytes");
        // Never overwrites: the work folder is fresh, so an existing file means something is wrong.
        assert!(copy_verified(&source, &dest).is_err());
    }

    #[test]
    fn work_folders_are_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let a = fresh_dir(dir.path()).unwrap();
        let b = fresh_dir(dir.path()).unwrap();
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
    }

    #[test]
    fn user_folders_are_writable_by_their_user() {
        // A temp folder belongs to the current user, so it must be refused for all users,
        // unless this test runs elevated, where the administrator's own account is trusted.
        let dir = tempfile::tempdir().unwrap();
        let verdict = writable_by_non_administrators(dir.path(), &[]).unwrap();
        assert_eq!(verdict.is_some(), !is_administrator(), "{verdict:?}");
    }

    #[test]
    fn windows_folders_are_administrator_only() {
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert_eq!(writable_by_non_administrators(&windows.join("System32"), &[]).unwrap(), None);
        let program_files = PathBuf::from(std::env::var_os("ProgramFiles").unwrap());
        assert_eq!(writable_by_non_administrators(&program_files, &[]).unwrap(), None);
    }

    /// Signs a freshly packed copy with a uniquely named test publisher, then removes the
    /// certificate again. Needs MakeAppx from the Windows SDK; skipped without it.
    #[test]
    fn signs_a_copy_and_leaves_no_key() {
        let Ok(tools) = super::super::tools::SdkTools::locate() else {
            println!("MakeAppx not found; local signing is covered by the explorer_command test on CI");
            return;
        };
        // SAFETY: COM for this test thread, balanced below.
        unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) }
            .ok()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let publisher = format!("CN=Lighter local signing test {}", random_hex());
        let manifest = crate::manifest::SparseManifest::new(publisher.clone(), PackageVersion::of_crate());
        crate::package::write_layout(&dir.path().join("layout"), &manifest).unwrap();
        let source = dir.path().join(PACKAGE_FILE_NAME);
        tools.pack(&dir.path().join("layout"), &source).unwrap();
        assert!(!read_package(&source).unwrap().signed, "MakeAppx leaves the package unsigned");

        let work_root = dir.path().join("work");
        let signed = sign_copy(Scope::User, &source, &work_root);
        let thumbprints: Vec<String> = signed.iter().map(|s| s.thumbprint.clone()).collect();
        let trusted = trusted_certificates(Scope::User, &thumbprints);
        let removed = remove_certificates(Scope::User, &thumbprints, std::slice::from_ref(&publisher));
        let identities = signed.as_ref().ok().map(|s| (read_package(&s.path), read_package(&source)));
        // SAFETY: balances CoInitializeEx above.
        unsafe { windows::Win32::System::Com::CoUninitialize() };

        let signed = signed.map_err(|e| e.to_string()).unwrap();
        assert!(signed.work_dir.starts_with(&work_root) && signed.path.is_file());
        let (copy, original) = identities.expect("read while COM was up");
        let copy = copy.unwrap();
        assert!(copy.signed, "the copy carries AppxSignature.p7x");
        assert_eq!(copy.publisher, publisher);
        assert!(!original.unwrap().signed, "the source is left as it was");
        let mine = |all: Vec<TrustedCertificate>| -> Vec<TrustedCertificate> {
            all.into_iter().filter(|t| thumbprints.contains(&t.thumbprint)).collect()
        };
        let trusted = mine(trusted.unwrap());
        assert_eq!(trusted.len(), 1, "{trusted:?}");
        assert_eq!(trusted[0].subject, publisher);
        assert_eq!(removed.unwrap(), thumbprints, "uninstall removes the certificate");
        assert!(mine(trusted_certificates(Scope::User, &thumbprints).unwrap()).is_empty());
        assert!(SigningKey::leftovers(Scope::User).is_empty(), "the signing key is deleted");
    }
}
