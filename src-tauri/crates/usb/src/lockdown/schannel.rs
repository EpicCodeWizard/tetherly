//! Paired lockdownd session over the mirror's own usbmux link, TLS by SChannel. The key is used
//! in memory and in a named CNG key that exists only for the TLS handshake (SChannel signs in
//! LSASS).

use super::PairRecord;
use crate::link::ByteChannel;
use crate::plist::{self, Layout, Node, Writer};
use std::ffi::c_void;
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authentication::Identity::*;
use windows::Win32::Security::Credentials::SecHandle;
use windows::Win32::Security::Cryptography::*;
use windows::core::{HRESULT, PCWSTR};

const KEY_PREFIX: &str = "ContinuityScreen-lockdown-session";

fn key_name() -> Vec<u16> {
    format!("{KEY_PREFIX}-{}", std::process::id())
        .encode_utf16()
        .chain([0])
        .collect()
}

/// Label ContinuityScreen, ProtocolVersion 2, the request, then `extra`, one entry per line.
fn request(req: &str, extra: &[(&str, &str)]) -> String {
    let mut w = Writer::default();
    w.kv("Label", "ContinuityScreen")
        .kv("ProtocolVersion", "2")
        .kv("Request", req);
    for (k, v) in extra {
        w.kv(k, *v);
    }
    w.finish_with(Layout::EntryLines)
}

fn pem_to_der(pem: &[u8]) -> Vec<u8> {
    let mut n = 0u32;
    unsafe {
        if CryptStringToBinaryA(pem, CRYPT_STRING_BASE64HEADER, None, &mut n, None, None).is_err() {
            return Vec::new();
        }
        let mut der = vec![0u8; n as usize];
        let _ = CryptStringToBinaryA(
            pem,
            CRYPT_STRING_BASE64HEADER,
            Some(der.as_mut_ptr()),
            &mut n,
            None,
            None,
        );
        der.truncate(n as usize);
        der
    }
}

/// Removes keys a crashed run left behind (prefix match on the fixed part of the name).
fn sweep_stale_keys(prov: NCRYPT_PROV_HANDLE) {
    unsafe {
        let mut kn: *mut NCryptKeyName = std::ptr::null_mut();
        let mut state: *mut c_void = std::ptr::null_mut();
        while NCryptEnumKeys(
            prov,
            PCWSTR::null(),
            &mut kn,
            &mut state,
            NCRYPT_SILENT_FLAG,
        )
        .is_ok()
        {
            let name = (*kn).pszName;
            if !name.is_null() && name.to_string().unwrap_or_default().starts_with(KEY_PREFIX) {
                let mut k = NCRYPT_KEY_HANDLE::default();
                if NCryptOpenKey(prov, &mut k, name, CERT_KEY_SPEC(0), NCRYPT_SILENT_FLAG).is_ok()
                    && NCryptDeleteKey(k, 0).is_err()
                {
                    let _ = NCryptFreeObject(NCRYPT_HANDLE(k.0));
                }
            }
            let _ = NCryptFreeBuffer(kn as *mut c_void);
            kn = std::ptr::null_mut();
        }
        if !state.is_null() {
            let _ = NCryptFreeBuffer(state);
        }
    }
}

pub struct LockdownClient<'a> {
    mux: Option<&'a mut dyn ByteChannel>,
    tls: bool,
    raw: Vec<u8>,
    plain: Vec<u8>,
    cred: Option<Box<SecHandle>>,
    ctx: Option<Box<SecHandle>>,
    cert: *mut CERT_CONTEXT,
    key: Option<NCRYPT_KEY_HANDLE>,
    key_name: Vec<u16>,
    hdr: usize,
    trl: usize,
}

impl Default for LockdownClient<'_> {
    fn default() -> Self {
        LockdownClient {
            mux: None,
            tls: false,
            raw: Vec::new(),
            plain: Vec::new(),
            cred: None,
            ctx: None,
            cert: std::ptr::null_mut(),
            key: None,
            key_name: key_name(),
            hdr: 0,
            trl: 0,
        }
    }
}

impl<'a> LockdownClient<'a> {
    fn mux(&mut self) -> &mut dyn ByteChannel {
        &mut **self.mux.as_mut().expect("lockdown channel")
    }

    fn send_plist(&mut self, xml: &str) -> bool {
        let mut m = Vec::with_capacity(4 + xml.len());
        m.extend_from_slice(&(xml.len() as u32).to_be_bytes());
        m.extend_from_slice(xml.as_bytes());
        if self.tls {
            self.tls_send(&m)
        } else {
            self.mux().send_data(&m)
        }
    }

    fn recv_plist(&mut self, timeout_ms: i32) -> Option<Node> {
        for _ in 0..64 {
            let buf = if self.tls {
                &mut self.plain
            } else {
                &mut self.raw
            };
            if buf.len() >= 4 {
                let n = u32::from_be_bytes(buf[..4].try_into().unwrap()) as usize;
                if buf.len() >= 4 + n {
                    // an unreadable reply reads as one without any of the keys asked for
                    let x = plist::parse(&buf[4..4 + n]).unwrap_or_default();
                    buf.drain(..4 + n);
                    return Some(x);
                }
            }
            if self.tls {
                let mut p = std::mem::take(&mut self.plain);
                let ok = self.tls_recv(&mut p, timeout_ms);
                self.plain = p;
                if !ok {
                    return None;
                }
            } else {
                let mut r = std::mem::take(&mut self.raw);
                let ok = self.mux().recv_data(&mut r, timeout_ms);
                self.raw = r;
                if !ok {
                    return None;
                }
            }
        }
        None
    }

    pub fn start_session(
        &mut self,
        mux: &'a mut dyn ByteChannel,
        pr: &PairRecord,
        log: &mut String,
    ) -> bool {
        self.mux = Some(mux);
        if !self.send_plist(&request("QueryType", &[])) {
            *log += "QueryType failed; ";
            return false;
        }
        let Some(x) = self.recv_plist(2000) else {
            *log += "QueryType failed; ";
            return false;
        };
        *log += &format!("type {}; ", x.text("Type"));
        let mut extra = vec![("HostID", pr.host_id.as_str())];
        if !pr.system_buid.is_empty() {
            extra.push(("SystemBUID", pr.system_buid.as_str()));
        }
        let x = if self.send_plist(&request("StartSession", &extra)) {
            self.recv_plist(3000)
        } else {
            None
        };
        let Some(x) = x else {
            *log += "StartSession: no reply; ";
            return false;
        };
        let e = x.text("Error");
        if !e.is_empty() {
            *log += &format!("StartSession error: {e}; ");
            return false;
        }
        let sid: String = x.text("SessionID").chars().take(8).collect();
        *log += &format!(
            "session {sid}..., SSL {}; ",
            x.text("EnableSessionSSL")
        );
        if x.text("EnableSessionSSL") != "true" {
            return true;
        }
        let ok = self.import_key(pr, log) && self.tls_handshake(log);
        // TLS 1.2 client auth uses the key only during the handshake: delete it now.
        unsafe {
            if !self.cert.is_null() {
                let _ = CertSetCertificateContextProperty(
                    self.cert,
                    CERT_KEY_PROV_INFO_PROP_ID,
                    0,
                    None,
                );
            }
            if let Some(k) = self.key.take() {
                let _ = NCryptDeleteKey(k, 0);
            }
        }
        ok
    }

    fn import_key(&mut self, pr: &PairRecord, log: &mut String) -> bool {
        let cert_der = pem_to_der(&pr.host_cert_pem);
        let mut key_der = pem_to_der(&pr.host_key_pem);
        unsafe {
            let cert =
                CertCreateCertificateContext(X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, &cert_der);
            if cert.is_null() {
                *log += "host certificate unreadable; ";
                return false;
            }
            self.cert = cert;
            let head = String::from_utf8_lossy(&pr.host_key_pem[..pr.host_key_pem.len().min(64)])
                .into_owned();
            let pkcs8 = head.contains("BEGIN PRIVATE KEY");
            let mut blob: *mut u8 = std::ptr::null_mut();
            let mut blob_len = 0u32;
            if !pkcs8
                && CryptDecodeObjectEx(
                    X509_ASN_ENCODING,
                    PKCS_RSA_PRIVATE_KEY,
                    &key_der,
                    CRYPT_DECODE_ALLOC_FLAG,
                    None,
                    Some(&mut blob as *mut *mut u8 as *mut c_void),
                    &mut blob_len,
                )
                .is_err()
            {
                *log += &format!("host key decode failed ({}); ", GetLastError().0);
                return false;
            }
            let mut prov = NCRYPT_PROV_HANDLE::default();
            let mut key = NCRYPT_KEY_HANDLE::default();
            let kn = PCWSTR(self.key_name.as_ptr());
            let mut r = NCryptOpenStorageProvider(&mut prov, MS_KEY_STORAGE_PROVIDER, 0);
            if r.is_ok() {
                sweep_stale_keys(prov);
                if pkcs8 {
                    let mut nb = BCryptBuffer {
                        cbBuffer: (self.key_name.len() * 2) as u32,
                        BufferType: NCRYPTBUFFER_PKCS_KEY_NAME,
                        pvBuffer: self.key_name.as_ptr() as *mut c_void,
                    };
                    let nd = BCryptBufferDesc {
                        ulVersion: 0,
                        cBuffers: 1,
                        pBuffers: &mut nb,
                    };
                    r = NCryptImportKey(
                        prov,
                        None,
                        NCRYPT_PKCS8_PRIVATE_KEY_BLOB,
                        Some(&nd),
                        &mut key,
                        &key_der,
                        NCRYPT_FLAGS(
                            NCRYPT_OVERWRITE_KEY_FLAG.0
                                | NCRYPT_DO_NOT_FINALIZE_FLAG
                                | NCRYPT_SILENT_FLAG.0,
                        ),
                    );
                } else {
                    r = NCryptCreatePersistedKey(
                        prov,
                        &mut key,
                        BCRYPT_RSA_ALGORITHM,
                        kn,
                        CERT_KEY_SPEC(0),
                        NCRYPT_OVERWRITE_KEY_FLAG,
                    );
                    if r.is_ok() {
                        r = NCryptSetProperty(
                            NCRYPT_HANDLE(key.0),
                            LEGACY_RSAPRIVATE_BLOB,
                            std::slice::from_raw_parts(blob, blob_len as usize),
                            NCRYPT_PERSIST_ONLY_FLAG,
                        );
                    }
                }
            }
            if r.is_ok() {
                r = NCryptFinalizeKey(key, NCRYPT_SILENT_FLAG);
            }
            if !blob.is_null() {
                std::ptr::write_bytes(blob, 0, blob_len as usize);
                let _ = LocalFree(Some(HLOCAL(blob as *mut c_void)));
            }
            for b in key_der.iter_mut() {
                std::ptr::write_volatile(b, 0);
            }
            if prov.0 != 0 {
                let _ = NCryptFreeObject(NCRYPT_HANDLE(prov.0));
            }
            if let Err(e) = r {
                if key.0 != 0 {
                    let _ = NCryptDeleteKey(key, 0);
                }
                *log += &format!("host key import failed (0x{:08X}); ", e.code().0 as u32);
                return false;
            }
            self.key = Some(key);
            let kpi = CRYPT_KEY_PROV_INFO {
                pwszContainerName: windows::core::PWSTR(self.key_name.as_ptr() as *mut u16),
                pwszProvName: windows::core::PWSTR(MS_KEY_STORAGE_PROVIDER.0 as *mut u16),
                dwProvType: 0,
                dwFlags: CRYPT_KEY_FLAGS(0),
                cProvParam: 0,
                rgProvParam: std::ptr::null_mut(),
                dwKeySpec: AT_KEYEXCHANGE.0,
            };
            let _ = CertSetCertificateContextProperty(
                cert,
                CERT_KEY_PROV_INFO_PROP_ID,
                0,
                Some(&kpi as *const _ as *const c_void),
            );
            // Sanity: does the pair record's key belong to its certificate?
            let hash: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
            let pad = BCRYPT_PKCS1_PADDING_INFO {
                pszAlgId: BCRYPT_SHA256_ALGORITHM,
            };
            let mut sig = [0u8; 1024];
            let mut sl = 0u32;
            let s1 = NCryptSignHash(
                key,
                Some(&pad as *const _ as *const c_void),
                &hash,
                Some(&mut sig),
                &mut sl,
                NCRYPT_FLAGS(BCRYPT_PAD_PKCS1.0),
            );
            let mut pubk = BCRYPT_KEY_HANDLE::default();
            let spki = &(*(*cert).pCertInfo).SubjectPublicKeyInfo;
            let i2 = CryptImportPublicKeyInfoEx2(
                X509_ASN_ENCODING,
                spki,
                CRYPT_IMPORT_PUBLIC_KEY_FLAGS(0),
                None,
                &mut pubk,
            );
            let mut v3 = -1i32;
            if s1.is_ok() && i2.is_ok() {
                v3 = BCryptVerifySignature(
                    pubk,
                    Some(&pad as *const _ as *const c_void),
                    &hash,
                    &sig[..sl as usize],
                    BCRYPT_PAD_PKCS1,
                )
                .0;
            }
            if !pubk.is_invalid() {
                let _ = BCryptDestroyKey(pubk);
            }
            let mut bits = [0u8; 4];
            let mut cb = 0u32;
            let _ = NCryptGetProperty(
                NCRYPT_HANDLE(key.0),
                NCRYPT_LENGTH_PROPERTY,
                Some(&mut bits),
                &mut cb,
                windows::Win32::Security::OBJECT_SECURITY_INFORMATION(0),
            );
            let cert_bits = CertGetPublicKeyLength(X509_ASN_ENCODING, spki);
            let pem_type = |pem: &[u8]| {
                let s = String::from_utf8_lossy(&pem[..pem.len().min(64)]).into_owned();
                match s.find("-----BEGIN ") {
                    Some(a) => s[a + 11..].split("-----").next().unwrap_or("").to_string(),
                    None => "no PEM header".into(),
                }
            };
            *log += &format!(
                "cert '{}' {}-bit, key '{}' ({} bytes PEM); ",
                pem_type(&pr.host_cert_pem),
                cert_bits,
                pem_type(&pr.host_key_pem),
                pr.host_key_pem.len()
            );
            *log += &format!(
                "key check: sign 0x{:08X} ({}-bit, sig {} bytes) import {} verify 0x{:08X} -> {}; ",
                s1.map(|_| 0).unwrap_or_else(|e| e.code().0) as u32,
                u32::from_le_bytes(bits),
                sl,
                i2.is_ok() as i32,
                v3 as u32,
                if v3 == 0 { "MATCH" } else { "mismatch" }
            );
        }
        true
    }

    fn tls_handshake(&mut self, log: &mut String) -> bool {
        let mut cred = Box::new(SecHandle::default());
        let mut ctx = Box::new(SecHandle::default());
        let mut certs = [self.cert];
        let sc = SCHANNEL_CRED {
            dwVersion: SCHANNEL_CRED_VERSION,
            cCreds: 1,
            paCred: certs.as_mut_ptr(),
            grbitEnabledProtocols: SP_PROT_TLS1_2_CLIENT,
            dwFlags: SCH_CRED_MANUAL_CRED_VALIDATION
                | SCH_CRED_NO_DEFAULT_CREDS
                | SCH_CRED_NO_SERVERNAME_CHECK,
            ..Default::default()
        };
        unsafe {
            if let Err(e) = AcquireCredentialsHandleW(
                PCWSTR::null(),
                UNISP_NAME_W,
                SECPKG_CRED_OUTBOUND,
                None,
                Some(&sc as *const _ as *const c_void),
                None,
                None,
                &mut *cred,
                None,
            ) {
                *log += &format!("AcquireCredentialsHandle 0x{:08X}; ", e.code().0 as u32);
                return false;
            }
        }
        let cred_ptr: *const SecHandle = &*cred;
        self.cred = Some(cred);
        let req = ISC_REQ_SEQUENCE_DETECT
            | ISC_REQ_REPLAY_DETECT
            | ISC_REQ_CONFIDENTIALITY
            | ISC_REQ_ALLOCATE_MEMORY
            | ISC_REQ_STREAM
            | ISC_REQ_MANUAL_CRED_VALIDATION
            | ISC_REQ_USE_SUPPLIED_CREDS;
        let mut first = true;
        let ctx_ptr: *mut SecHandle = &mut *ctx;
        self.ctx = Some(ctx);
        for iter in 0..64 {
            let mut inb = [
                SecBuffer {
                    cbBuffer: self.raw.len() as u32,
                    BufferType: SECBUFFER_TOKEN,
                    pvBuffer: self.raw.as_mut_ptr() as *mut c_void,
                },
                SecBuffer {
                    cbBuffer: 0,
                    BufferType: SECBUFFER_EMPTY,
                    pvBuffer: std::ptr::null_mut(),
                },
            ];
            let mut outb = [SecBuffer {
                cbBuffer: 0,
                BufferType: SECBUFFER_TOKEN,
                pvBuffer: std::ptr::null_mut(),
            }];
            let in_d = SecBufferDesc {
                ulVersion: SECBUFFER_VERSION,
                cBuffers: 2,
                pBuffers: inb.as_mut_ptr(),
            };
            let mut out_d = SecBufferDesc {
                ulVersion: SECBUFFER_VERSION,
                cBuffers: 1,
                pBuffers: outb.as_mut_ptr(),
            };
            let mut attr = 0u32;
            let ss: HRESULT = unsafe {
                InitializeSecurityContextW(
                    Some(cred_ptr),
                    if first { None } else { Some(ctx_ptr) },
                    None,
                    req,
                    0,
                    0,
                    if first { None } else { Some(&in_d) },
                    0,
                    Some(ctx_ptr),
                    Some(&mut out_d),
                    &mut attr,
                    None,
                )
            };
            if logging::console::mirror().verbose() {
                *log += &format!(
                    "[isc {iter}: in {} -> 0x{:08X} out {} extra {}] ",
                    self.raw.len(),
                    ss.0 as u32,
                    outb[0].cbBuffer,
                    if inb[1].BufferType == SECBUFFER_EXTRA {
                        inb[1].cbBuffer
                    } else {
                        0
                    }
                );
            }
            first = false;
            if outb[0].cbBuffer != 0 && !outb[0].pvBuffer.is_null() {
                let tok = unsafe {
                    std::slice::from_raw_parts(
                        outb[0].pvBuffer as *const u8,
                        outb[0].cbBuffer as usize,
                    )
                }
                .to_vec();
                unsafe {
                    let _ = FreeContextBuffer(outb[0].pvBuffer);
                }
                if !self.mux().send_data(&tok) {
                    *log += "TLS: send failed; ";
                    return false;
                }
            }
            if ss == SEC_E_INCOMPLETE_MESSAGE {
                let mut r = std::mem::take(&mut self.raw);
                let ok = self.mux().recv_data(&mut r, 3000);
                self.raw = r;
                if !ok {
                    *log += "TLS: device stopped answering; ";
                    return false;
                }
                continue;
            }
            if ss != SEC_E_OK && ss != SEC_I_CONTINUE_NEEDED && ss != SEC_I_INCOMPLETE_CREDENTIALS {
                if self.raw.len() == 7 && self.raw[0] == 0x15 {
                    *log += &format!(
                        "device sent TLS alert level {} description {}; ",
                        self.raw[5], self.raw[6]
                    );
                }
                *log += &format!("TLS handshake failed 0x{:08X}; ", ss.0 as u32);
                return false;
            }
            if ss == SEC_I_INCOMPLETE_CREDENTIALS {
                continue; // same input again, now with the client certificate
            }
            if inb[1].BufferType == SECBUFFER_EXTRA && inb[1].cbBuffer != 0 {
                let n = inb[1].cbBuffer as usize;
                let extra = self.raw[self.raw.len() - n..].to_vec();
                self.raw = extra;
            } else if iter > 0 || !self.raw.is_empty() {
                self.raw.clear();
            }
            if ss == SEC_E_OK {
                let mut sz = SecPkgContext_StreamSizes::default();
                let mut ci = SecPkgContext_ConnectionInfo::default();
                unsafe {
                    let _ = QueryContextAttributesW(
                        ctx_ptr,
                        SECPKG_ATTR_STREAM_SIZES,
                        &mut sz as *mut _ as *mut c_void,
                    );
                    let _ = QueryContextAttributesW(
                        ctx_ptr,
                        SECPKG_ATTR_CONNECTION_INFO,
                        &mut ci as *mut _ as *mut c_void,
                    );
                }
                self.hdr = sz.cbHeader as usize;
                self.trl = sz.cbTrailer as usize;
                *log += &format!("TLS up (protocol 0x{:X}); ", ci.dwProtocol);
                self.tls = true;
                self.plain.clear();
                return true;
            }
            if ss == SEC_I_CONTINUE_NEEDED && self.raw.is_empty() {
                let mut r = std::mem::take(&mut self.raw);
                let ok = self.mux().recv_data(&mut r, 3000);
                self.raw = r;
                if !ok {
                    *log += "TLS: no handshake data from the device; ";
                    return false;
                }
            }
        }
        *log += "TLS: too many handshake rounds; ";
        false
    }

    fn tls_send(&mut self, p: &[u8]) -> bool {
        let (h, t) = (self.hdr, self.trl);
        let mut buf = vec![0u8; h + p.len() + t];
        buf[h..h + p.len()].copy_from_slice(p);
        let base = buf.as_mut_ptr();
        let mut b = [
            SecBuffer {
                cbBuffer: h as u32,
                BufferType: SECBUFFER_STREAM_HEADER,
                pvBuffer: base as *mut c_void,
            },
            SecBuffer {
                cbBuffer: p.len() as u32,
                BufferType: SECBUFFER_DATA,
                pvBuffer: unsafe { base.add(h) } as *mut c_void,
            },
            SecBuffer {
                cbBuffer: t as u32,
                BufferType: SECBUFFER_STREAM_TRAILER,
                pvBuffer: unsafe { base.add(h + p.len()) } as *mut c_void,
            },
            SecBuffer {
                cbBuffer: 0,
                BufferType: SECBUFFER_EMPTY,
                pvBuffer: std::ptr::null_mut(),
            },
        ];
        let d = SecBufferDesc {
            ulVersion: SECBUFFER_VERSION,
            cBuffers: 4,
            pBuffers: b.as_mut_ptr(),
        };
        let ctx: *const SecHandle = &**self.ctx.as_ref().unwrap();
        if unsafe { EncryptMessage(ctx, 0, &d, 0) } != SEC_E_OK {
            return false;
        }
        let n = (b[0].cbBuffer + b[1].cbBuffer + b[2].cbBuffer) as usize;
        self.mux().send_data(&buf[..n])
    }

    fn tls_recv(&mut self, out: &mut Vec<u8>, timeout_ms: i32) -> bool {
        for _ in 0..16 {
            if !self.raw.is_empty() {
                let mut b = [
                    SecBuffer {
                        cbBuffer: self.raw.len() as u32,
                        BufferType: SECBUFFER_DATA,
                        pvBuffer: self.raw.as_mut_ptr() as *mut c_void,
                    },
                    SecBuffer {
                        cbBuffer: 0,
                        BufferType: SECBUFFER_EMPTY,
                        pvBuffer: std::ptr::null_mut(),
                    },
                    SecBuffer {
                        cbBuffer: 0,
                        BufferType: SECBUFFER_EMPTY,
                        pvBuffer: std::ptr::null_mut(),
                    },
                    SecBuffer {
                        cbBuffer: 0,
                        BufferType: SECBUFFER_EMPTY,
                        pvBuffer: std::ptr::null_mut(),
                    },
                ];
                let d = SecBufferDesc {
                    ulVersion: SECBUFFER_VERSION,
                    cBuffers: 4,
                    pBuffers: b.as_mut_ptr(),
                };
                let ctx: *const SecHandle = &**self.ctx.as_ref().unwrap();
                let ss = unsafe { DecryptMessage(ctx, &d, 0, None) };
                if ss == SEC_E_OK {
                    let mut extra = Vec::new();
                    for x in &b {
                        let s = || unsafe {
                            std::slice::from_raw_parts(x.pvBuffer as *const u8, x.cbBuffer as usize)
                        };
                        if x.BufferType == SECBUFFER_DATA {
                            out.extend_from_slice(s());
                        }
                        if x.BufferType == SECBUFFER_EXTRA {
                            extra = s().to_vec();
                        }
                    }
                    self.raw = extra;
                    return true;
                }
                if ss != SEC_E_INCOMPLETE_MESSAGE {
                    return false;
                }
            }
            let mut r = std::mem::take(&mut self.raw);
            let ok = self.mux().recv_data(&mut r, timeout_ms);
            self.raw = r;
            if !ok {
                return false;
            }
        }
        false
    }

    pub fn get_value(&mut self, key: &str, domain: Option<&str>) -> Option<String> {
        let mut extra = vec![("Key", key)];
        if let Some(d) = domain {
            extra.push(("Domain", d));
        }
        if !self.send_plist(&request("GetValue", &extra)) {
            return None;
        }
        let x = self.recv_plist(3000)?;
        Some(x.text("Value"))
    }

    pub fn close(&mut self) {
        unsafe {
            if let Some(c) = self.ctx.take() {
                let _ = DeleteSecurityContext(&*c);
            }
            if let Some(c) = self.cred.take() {
                let _ = FreeCredentialsHandle(&*c);
            }
            if !self.cert.is_null() {
                let _ = CertFreeCertificateContext(Some(self.cert));
                self.cert = std::ptr::null_mut();
            }
            if let Some(k) = self.key.take() {
                let _ = NCryptDeleteKey(k, 0); // also frees the handle
            }
        }
        self.tls = false;
    }
}

impl Drop for LockdownClient<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_bytes() {
        let x = request("GetValue", &[("Key", "DeviceName")]);
        let want = "<plist version=\"1.0\">\n<dict>\n\
<key>Label</key><string>ContinuityScreen</string>\n\
<key>ProtocolVersion</key><string>2</string>\n\
<key>Request</key><string>GetValue</string>\n\
<key>Key</key><string>DeviceName</string>\n</dict>\n</plist>\n";
        assert!(x.ends_with(want), "{x}");
    }

    #[test]
    fn reply_values() {
        let x = plist::parse(b"<plist><dict><key>Request</key><string>StartSession</string><key>EnableSessionSSL</key><true/><key>SessionID</key><string>ABCDEF0123</string><key>Value</key><integer>1284</integer></dict></plist>").unwrap();
        assert_eq!(x.text("EnableSessionSSL"), "true");
        assert_eq!(x.text("SessionID"), "ABCDEF0123");
        assert_eq!(x.text("Value"), "1284");
        assert_eq!(x.text("Error"), "");
    }
}
