//! The local code-signing certificate and the one-device catalog, without signtool or Inf2Cat:
//! CNG key + `CertCreateSelfSignCertificate` (what `New-SelfSignedCertificate -Type
//! CodeSigningCert` made), the catalog from a CDF through `CryptCATCDF*` (what makecat does; it
//! replaces Inf2Cat), `SignerSignEx2` (what `signtool sign /fd sha256` calls), and the cert
//! stores (`Cert:\LocalMachine\My`, `Root`, `TrustedPublisher`).

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HANDLE, HWND, SYSTEMTIME};
use windows::Win32::Security::Cryptography::Catalog::*;
use windows::Win32::Security::Cryptography::*;
use windows::Win32::System::SystemInformation::GetSystemTime;
use windows::core::{HSTRING, PCSTR, PCWSTR, PSTR, PWSTR, s};

pub const SUBJECT: &str = "CN=ContinuityScreen local driver signing";
/// The catalog's OS attribute for every Windows 10/11 x64 release (Inf2Cat's 10_X64,
/// 10_RS5_X64 and 10_GE_X64 all map to it).
pub const OS_ATTR: &str = "2:10.0";

/// Where keys and certificates live: the machine (the real switch) or this user (tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Machine,
    User,
}

impl Scope {
    fn key_flags(self) -> NCRYPT_FLAGS {
        match self {
            Scope::Machine => NCRYPT_MACHINE_KEY_FLAG | NCRYPT_SILENT_FLAG,
            Scope::User => NCRYPT_SILENT_FLAG,
        }
    }
    fn store_flags(self) -> u32 {
        match self {
            Scope::Machine => CERT_SYSTEM_STORE_LOCAL_MACHINE,
            Scope::User => CERT_SYSTEM_STORE_CURRENT_USER,
        }
    }
}

const ENC: CERT_QUERY_ENCODING_TYPE = CERT_QUERY_ENCODING_TYPE(X509_ASN_ENCODING.0 | PKCS_7_ASN_ENCODING.0);

/// A certificate context we own.
pub struct Cert(pub *const CERT_CONTEXT);
impl Drop for Cert {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a context we hold one reference to.
            unsafe {
                let _ = CertFreeCertificateContext(Some(self.0));
            }
        }
    }
}

impl Cert {
    /// The DER bytes (what a .cer file holds).
    pub fn encoded(&self) -> Vec<u8> {
        // SAFETY: the context is valid while self lives.
        unsafe { std::slice::from_raw_parts((*self.0).pbCertEncoded, (*self.0).cbCertEncoded as usize).to_vec() }
    }

    /// SHA-1 thumbprint, upper-case hex (what `Cert:\` shows).
    pub fn thumbprint(&self) -> String {
        let mut buf = [0u8; 20];
        let mut n = 20u32;
        // SAFETY: a 20-byte buffer for a SHA-1 hash.
        let _ = unsafe { CertGetCertificateContextProperty(self.0, CERT_SHA1_HASH_PROP_ID, Some(buf.as_mut_ptr() as *mut _), &mut n) };
        buf[..n as usize].iter().map(|b| format!("{b:02X}")).collect()
    }
}

struct Store(HCERTSTORE);
impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: a store we opened.
        let _ = unsafe { CertCloseStore(Some(self.0), 0) };
    }
}

fn open_store(scope: Scope, name: &str) -> Result<Store, String> {
    let n = HSTRING::from(name);
    // SAFETY: the name outlives the call.
    unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            CERT_QUERY_ENCODING_TYPE(0),
            None,
            CERT_OPEN_STORE_FLAGS(scope.store_flags()),
            Some(n.as_ptr() as *const _),
        )
    }
    .map(Store)
    .map_err(|e| format!("cannot open the {name} certificate store: {e}"))
}

fn encode(struct_type: PCSTR, info: *const core::ffi::c_void) -> Result<Vec<u8>, String> {
    let mut n = 0u32;
    // SAFETY: size query, then a buffer of that size.
    unsafe {
        CryptEncodeObjectEx(X509_ASN_ENCODING, struct_type, info, CRYPT_ENCODE_OBJECT_FLAGS(0), None, None, &mut n)
            .map_err(|e| format!("encode: {e}"))?;
        let mut buf = vec![0u8; n as usize];
        CryptEncodeObjectEx(X509_ASN_ENCODING, struct_type, info, CRYPT_ENCODE_OBJECT_FLAGS(0), None, Some(buf.as_mut_ptr() as *mut _), &mut n)
            .map_err(|e| format!("encode: {e}"))?;
        buf.truncate(n as usize);
        Ok(buf)
    }
}

fn provider() -> Result<NCRYPT_PROV_HANDLE, String> {
    let mut p = NCRYPT_PROV_HANDLE::default();
    // SAFETY: out pointer is valid.
    unsafe { NCryptOpenStorageProvider(&mut p, MS_KEY_STORAGE_PROVIDER, 0) }.map_err(|e| format!("key storage provider: {e}"))?;
    Ok(p)
}

/// A self-signed code-signing certificate (RSA 2048, SHA-256, 5 years, key usage digital
/// signature, EKU code signing) whose private key is the persisted CNG key `container`.
pub fn create_code_signing_cert(scope: Scope, container: &str) -> Result<Cert, String> {
    // SAFETY: every pointer handed to CryptoAPI points into a local that outlives the call;
    // handles are freed on every path.
    unsafe {
        let prov = provider()?;
        let mut key = NCRYPT_KEY_HANDLE::default();
        let name = HSTRING::from(container);
        let r = (|| -> Result<Cert, String> {
            NCryptCreatePersistedKey(prov, &mut key, BCRYPT_RSA_ALGORITHM, &name, CERT_KEY_SPEC(0), scope.key_flags())
                .map_err(|e| format!("cannot create the signing key: {e}"))?;
            NCryptSetProperty(NCRYPT_HANDLE(key.0), NCRYPT_LENGTH_PROPERTY, &2048u32.to_le_bytes(), NCRYPT_FLAGS(0))
                .map_err(|e| format!("key length: {e}"))?;
            NCryptFinalizeKey(key, NCRYPT_SILENT_FLAG).map_err(|e| format!("cannot create the signing key: {e}"))?;

            let subj = HSTRING::from(SUBJECT);
            let mut n = 0u32;
            CertStrToNameW(X509_ASN_ENCODING, &subj, CERT_X500_NAME_STR, None, None, &mut n, None)
                .map_err(|e| format!("subject: {e}"))?;
            let mut subject = vec![0u8; n as usize];
            CertStrToNameW(X509_ASN_ENCODING, &subj, CERT_X500_NAME_STR, None, Some(subject.as_mut_ptr()), &mut n, None)
                .map_err(|e| format!("subject: {e}"))?;
            let subject_blob = CRYPT_INTEGER_BLOB { cbData: n, pbData: subject.as_mut_ptr() };

            let mut eku_oid = *b"1.3.6.1.5.5.7.3.3\0";
            let mut eku_list = [PSTR(eku_oid.as_mut_ptr())];
            let eku = CTL_USAGE { cUsageIdentifier: 1, rgpszUsageIdentifier: eku_list.as_mut_ptr() };
            let mut eku_der = encode(X509_ENHANCED_KEY_USAGE, &eku as *const _ as *const _)?;
            let mut ku_bits = [0x80u8]; // CERT_DIGITAL_SIGNATURE_KEY_USAGE
            let ku = CRYPT_BIT_BLOB { cbData: 1, pbData: ku_bits.as_mut_ptr(), cUnusedBits: 7 };
            let mut ku_der = encode(X509_KEY_USAGE, &ku as *const _ as *const _)?;
            let mut eku_ext_oid = *b"2.5.29.37\0";
            let mut ku_ext_oid = *b"2.5.29.15\0";
            let mut exts = [
                CERT_EXTENSION {
                    pszObjId: PSTR(eku_ext_oid.as_mut_ptr()),
                    fCritical: false.into(),
                    Value: CRYPT_INTEGER_BLOB { cbData: eku_der.len() as u32, pbData: eku_der.as_mut_ptr() },
                },
                CERT_EXTENSION {
                    pszObjId: PSTR(ku_ext_oid.as_mut_ptr()),
                    fCritical: true.into(),
                    Value: CRYPT_INTEGER_BLOB { cbData: ku_der.len() as u32, pbData: ku_der.as_mut_ptr() },
                },
            ];
            let ext_list = CERT_EXTENSIONS { cExtension: 2, rgExtension: exts.as_mut_ptr() };

            let mut container_w: Vec<u16> = container.encode_utf16().chain(Some(0)).collect();
            let mut prov_name: Vec<u16> = "Microsoft Software Key Storage Provider".encode_utf16().chain(Some(0)).collect();
            let prov_info = CRYPT_KEY_PROV_INFO {
                pwszContainerName: PWSTR(container_w.as_mut_ptr()),
                pwszProvName: PWSTR(prov_name.as_mut_ptr()),
                dwProvType: 0,
                dwFlags: if scope == Scope::Machine { CRYPT_MACHINE_KEYSET } else { CRYPT_KEY_FLAGS(0) },
                cProvParam: 0,
                rgProvParam: std::ptr::null_mut(),
                dwKeySpec: 0,
            };
            let mut alg_oid = *b"1.2.840.113549.1.1.11\0";
            let alg = CRYPT_ALGORITHM_IDENTIFIER { pszObjId: PSTR(alg_oid.as_mut_ptr()), Parameters: CRYPT_INTEGER_BLOB::default() };
            let start: SYSTEMTIME = GetSystemTime();
            let mut end = start;
            end.wYear += 5;
            if end.wMonth == 2 && end.wDay == 29 {
                end.wDay = 28;
            }
            let ctx = CertCreateSelfSignCertificate(
                Some(HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(key.0)),
                &subject_blob,
                CERT_CREATE_SELFSIGN_FLAGS(0),
                Some(&prov_info),
                Some(&alg),
                Some(&start),
                Some(&end),
                Some(&ext_list),
            );
            if ctx.is_null() {
                return Err(format!("cannot create the certificate: {}", windows::core::Error::from_thread()));
            }
            Ok(Cert(ctx))
        })();
        if !key.is_invalid() {
            let _ = NCryptFreeObject(NCRYPT_HANDLE(key.0));
        }
        let _ = NCryptFreeObject(NCRYPT_HANDLE(prov.0));
        if r.is_err() {
            let _ = delete_key(scope, container);
        }
        r
    }
}

/// Deletes the persisted private key. Ok when it does not exist.
pub fn delete_key(scope: Scope, container: &str) -> Result<(), String> {
    // SAFETY: handles are freed (NCryptDeleteKey frees the key handle itself).
    unsafe {
        let prov = provider()?;
        let mut key = NCRYPT_KEY_HANDLE::default();
        let r = match NCryptOpenKey(prov, &mut key, &HSTRING::from(container), CERT_KEY_SPEC(0), scope.key_flags()) {
            Ok(()) => NCryptDeleteKey(key, NCRYPT_SILENT_FLAG.0).map_err(|e| format!("cannot delete the signing key: {e}")),
            Err(_) => Ok(()),
        };
        let _ = NCryptFreeObject(NCRYPT_HANDLE(prov.0));
        r
    }
}

/// True when the persisted key still exists.
pub fn key_exists(scope: Scope, container: &str) -> bool {
    // SAFETY: handles are freed.
    unsafe {
        let Ok(prov) = provider() else { return false };
        let mut key = NCRYPT_KEY_HANDLE::default();
        let ok = NCryptOpenKey(prov, &mut key, &HSTRING::from(container), CERT_KEY_SPEC(0), scope.key_flags()).is_ok();
        if ok {
            let _ = NCryptFreeObject(NCRYPT_HANDLE(key.0));
        }
        let _ = NCryptFreeObject(NCRYPT_HANDLE(prov.0));
        ok
    }
}

/// Adds the certificate (with its key link) to `store`.
pub fn add_to_store(scope: Scope, store: &str, cert: &Cert) -> Result<(), String> {
    let s = open_store(scope, store)?;
    // SAFETY: valid store and context.
    unsafe { CertAddCertificateContextToStore(Some(s.0), cert.0, CERT_STORE_ADD_NEW, None) }
        .map_err(|e| format!("cannot add the certificate to {store}: {e}"))
}

/// Adds only the public certificate (`Import-Certificate` of the exported .cer) to `store`.
pub fn add_public_to_store(scope: Scope, store: &str, der: &[u8]) -> Result<(), String> {
    let s = open_store(scope, store)?;
    // SAFETY: valid store; the bytes outlive the call.
    unsafe { CertAddEncodedCertificateToStore(Some(s.0), X509_ASN_ENCODING, der, CERT_STORE_ADD_REPLACE_EXISTING, None) }
        .map_err(|e| format!("cannot add the certificate to {store}: {e}"))
}

fn thumb_bytes(thumb: &str) -> Vec<u8> {
    (0..thumb.len() / 2)
        .filter_map(|i| u8::from_str_radix(&thumb[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

/// Removes every certificate with this thumbprint from `store`; how many.
pub fn remove_from_store(scope: Scope, store: &str, thumb: &str) -> Result<usize, String> {
    let s = open_store(scope, store)?;
    let mut hash = thumb_bytes(thumb);
    let blob = CRYPT_INTEGER_BLOB { cbData: hash.len() as u32, pbData: hash.as_mut_ptr() };
    let mut n = 0;
    // SAFETY: CertDeleteCertificateFromStore frees the found context.
    unsafe {
        loop {
            let c = CertFindCertificateInStore(s.0, ENC, 0, CERT_FIND_SHA1_HASH, Some(&blob as *const _ as *const _), None);
            if c.is_null() {
                break;
            }
            CertDeleteCertificateFromStore(c).map_err(|e| format!("cannot remove the certificate from {store}: {e}"))?;
            n += 1;
        }
    }
    Ok(n)
}

pub fn in_store(scope: Scope, store: &str, thumb: &str) -> bool {
    let Ok(s) = open_store(scope, store) else { return false };
    let mut hash = thumb_bytes(thumb);
    let blob = CRYPT_INTEGER_BLOB { cbData: hash.len() as u32, pbData: hash.as_mut_ptr() };
    // SAFETY: the found context is freed.
    unsafe {
        let c = CertFindCertificateInStore(s.0, ENC, 0, CERT_FIND_SHA1_HASH, Some(&blob as *const _ as *const _), None);
        if c.is_null() {
            return false;
        }
        let _ = CertFreeCertificateContext(Some(c));
        true
    }
}

/// The CDF text for `cat_name` in `dir` with one entry per file (tag `<hash>F<n>`, each with the
/// OS attribute).
pub fn cdf_text(cat_name: &str, dir: &Path, files: &[PathBuf]) -> String {
    let mut s = format!(
        "[CatalogHeader]\r\nName={cat_name}\r\nResultDir={}\r\nPublicVersion=0x0000001\r\nEncodingType=0x00010001\r\nCATATTR1=0x10010001:OSAttr:{OS_ATTR}\r\n[CatalogFiles]\r\n",
        dir.display()
    );
    for (i, f) in files.iter().enumerate() {
        s.push_str(&format!("<hash>F{i}={}\r\n<hash>F{i}ATTR1=0x10010001:OSAttr:{OS_ATTR}\r\n", f.display()));
    }
    s
}

unsafe extern "system" fn cdf_error(_area: u32, _err: u32, _line: PCWSTR) {}

/// Files a driver catalog covers: the INF and every .sys and .dll under `dir`.
pub fn catalog_members(dir: &Path) -> Vec<PathBuf> {
    fn walk(d: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(rd) = std::fs::read_dir(d) {
            let mut v: Vec<_> = rd.flatten().map(|e| e.path()).collect();
            v.sort();
            for p in v {
                if p.is_dir() {
                    walk(&p, out);
                } else if p
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| ["inf", "sys", "dll"].contains(&x.to_ascii_lowercase().as_str()))
                {
                    out.push(p);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out
}

/// Writes `<dir>\<cat_name>` (unsigned) covering [`catalog_members`]. Replaces Inf2Cat.
pub fn make_catalog(dir: &Path, cat_name: &str) -> Result<PathBuf, String> {
    let files = catalog_members(dir);
    if files.is_empty() {
        return Err(format!("nothing to catalog in {}", dir.display()));
    }
    let cdf = dir.join(format!("{cat_name}.cdf"));
    std::fs::write(&cdf, cdf_text(cat_name, dir, &files)).map_err(|e| format!("{}: {e}", cdf.display()))?;
    let cat = dir.join(cat_name);
    let _ = std::fs::remove_file(&cat);
    // SAFETY: the CDF handle is closed once; member pointers are owned by it.
    unsafe {
        let h = CryptCATCDFOpen(&HSTRING::from(cdf.as_os_str()), Some(cdf_error));
        if h.is_null() {
            let _ = std::fs::remove_file(&cdf);
            return Err(format!("cannot open the catalog definition: {}", windows::core::Error::from_thread()));
        }
        let mut tag = PWSTR::null();
        let mut member: *const CRYPTCATMEMBER = std::ptr::null();
        loop {
            tag = CryptCATCDFEnumMembersByCDFTagEx(h, tag, Some(cdf_error), std::ptr::addr_of_mut!(member) as *const _, true, std::ptr::null());
            if tag.is_null() {
                break;
            }
        }
        let closed = CryptCATCDFClose(h).as_bool();
        let _ = std::fs::remove_file(&cdf);
        if !closed || !cat.exists() {
            return Err("the catalog was not produced".into());
        }
    }
    Ok(cat)
}

/// Authenticode-signs `file` (a catalog) with `cert`, SHA-256, no timestamp: `signtool sign
/// /sha1 <thumb> /fd sha256 <file>`.
pub fn sign_file(file: &Path, cert: &Cert) -> Result<(), String> {
    let name = HSTRING::from(file.as_os_str());
    let mut fi = SIGNER_FILE_INFO {
        cbSize: std::mem::size_of::<SIGNER_FILE_INFO>() as u32,
        pwszFileName: PCWSTR(name.as_ptr()),
        hFile: HANDLE::default(),
    };
    let mut index = 0u32;
    let subject = SIGNER_SUBJECT_INFO {
        cbSize: std::mem::size_of::<SIGNER_SUBJECT_INFO>() as u32,
        pdwIndex: &mut index,
        dwSubjectChoice: SIGNER_SUBJECT_FILE,
        Anonymous: SIGNER_SUBJECT_INFO_0 { pSignerFileInfo: &mut fi },
    };
    let mut store_info = SIGNER_CERT_STORE_INFO {
        cbSize: std::mem::size_of::<SIGNER_CERT_STORE_INFO>() as u32,
        pSigningCert: cert.0,
        dwCertPolicy: SIGNER_CERT_POLICY_CHAIN,
        hCertStore: HCERTSTORE::default(),
    };
    let signer = SIGNER_CERT {
        cbSize: std::mem::size_of::<SIGNER_CERT>() as u32,
        dwCertChoice: SIGNER_CERT_STORE,
        Anonymous: SIGNER_CERT_0 { pCertStoreInfo: &mut store_info },
        hwnd: HWND::default(),
    };
    let sig = SIGNER_SIGNATURE_INFO {
        cbSize: std::mem::size_of::<SIGNER_SIGNATURE_INFO>() as u32,
        algidHash: CALG_SHA_256,
        dwAttrChoice: SIGNER_NO_ATTR,
        Anonymous: SIGNER_SIGNATURE_INFO_0::default(),
        psAuthenticated: std::ptr::null_mut(),
        psUnauthenticated: std::ptr::null_mut(),
    };
    let mut ctx: *mut SIGNER_CONTEXT = std::ptr::null_mut();
    // SAFETY: every struct above lives until the call returns; the context is freed.
    unsafe {
        let r = SignerSignEx2(
            SIGNER_SIGN_FLAGS(0),
            &subject,
            &signer,
            &sig,
            None,
            None,
            s!(""),
            PCWSTR::null(),
            None,
            None,
            &mut ctx,
            None,
            None,
        );
        if !ctx.is_null() {
            let _ = SignerFreeSignerContext(ctx);
        }
        r.map_err(|e| format!("signing {} failed: {e}", file.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tetherly-sign-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("amd64")).unwrap();
        d
    }

    #[test]
    fn cdf_lists_every_member_with_the_os_attribute() {
        let t = cdf_text("x.cat", Path::new(r"C:\p"), &[PathBuf::from(r"C:\p\a.inf"), PathBuf::from(r"C:\p\amd64\b.sys")]);
        assert!(t.contains("Name=x.cat\r\nResultDir=C:\\p\r\n"));
        assert!(t.contains("CATATTR1=0x10010001:OSAttr:2:10.0"));
        assert!(t.contains("<hash>F1=C:\\p\\amd64\\b.sys\r\n<hash>F1ATTR1=0x10010001:OSAttr:2:10.0"));
    }

    #[test]
    fn makes_an_unsigned_catalog() {
        let d = tmp("cat");
        std::fs::write(d.join("x.inf"), "[Version]\r\nSignature=\"$Windows NT$\"\r\n").unwrap();
        std::fs::write(d.join("amd64").join("x.sys"), vec![7u8; 4096]).unwrap();
        std::fs::write(d.join("amd64").join("tool.exe"), b"not in the catalog").unwrap();
        assert_eq!(catalog_members(&d).len(), 2);
        let cat = make_catalog(&d, "x.cat").unwrap();
        assert!(std::fs::metadata(&cat).unwrap().len() > 100);
        assert!(!d.join("x.cat.cdf").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Creates a user-scope key (deleted at the end) and a certificate that only lives in
    /// memory, signs a catalog with it. Changes nothing lasting; run with --ignored.
    #[test]
    #[ignore]
    fn signs_a_catalog_with_a_throwaway_user_key() {
        let d = tmp("signed");
        std::fs::write(d.join("x.inf"), "[Version]\r\nSignature=\"$Windows NT$\"\r\n").unwrap();
        std::fs::write(d.join("amd64").join("x.sys"), vec![9u8; 2048]).unwrap();
        let cat = make_catalog(&d, "x.cat").unwrap();
        let container = format!("tetherly-test-{}", std::process::id());
        let cert = create_code_signing_cert(Scope::User, &container).unwrap();
        assert_eq!(cert.thumbprint().len(), 40);
        let before = std::fs::metadata(&cat).unwrap().len();
        let r = sign_file(&cat, &cert);
        drop(cert);
        delete_key(Scope::User, &container).unwrap();
        assert!(!key_exists(Scope::User, &container));
        r.unwrap();
        assert!(std::fs::metadata(&cat).unwrap().len() > before);
        let s = tetherly_windows::setup::sys::signature(&cat);
        // signed, but by a root this PC does not trust
        assert_ne!(s.status, "NotSigned", "{s:?}");
        assert!(s.signer.as_deref().unwrap_or("").contains("ContinuityScreen") || !s.valid, "{s:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
