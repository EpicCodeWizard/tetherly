//! The real [`Backend`]: Impactor's `plume_core` and `plume_utils` for Apple and signing,
//! `idevice` for the phone, always through Apple's usbmux (Apple Mobile Device Service on
//! 127.0.0.1:27015), never Tetherly's csmuxd or its libusb0 driver: the app moves the phone back
//! to Apple's driver before a sideload call (`wired::sideload_prepare`). The pair record is read
//! and used inside idevice only; nothing here reads, prints or copies it.

use crate::bundleid::{self, BundleIdMode};
use crate::config::Paths;
use crate::ipa::{self, IpaInfo};
use crate::pipeline::{AppIds, Backend, CertInfo, DeviceRef, DeviceStatus, ProfileInfo};
use crate::store::SessionTokens;
use chrono::{DateTime, Utc};
use idevice::afc::opcode::AfcFopenMode;
use idevice::afc::AfcClient;
use idevice::amfi::AmfiClient;
use idevice::installation_proxy::InstallationProxyClient;
use idevice::lockdown::LockdownClient;
use idevice::provider::UsbmuxdProvider;
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection};
use idevice::IdeviceService;
use plume_core::developer::DeveloperSession;
use plume_core::{AnisetteConfiguration, CertificateIdentity, MachO, MobileProvision};
use plume_utils::{Bundle, BundleType, Package, PlistInfoTrait, Signer, SignerOptions};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const LABEL: &str = "tetherly_sideload";
const STAGING: &str = "PublicStaging";

/// Error text for classification: Display and Debug, since idevice's Display is terse.
pub fn err_text<E: std::fmt::Display + std::fmt::Debug>(e: E) -> String {
    format!("{e} ({e:?})")
}

/// Where every sideload call talks to the phone: Apple's usbmux, whatever the cable's route
/// ([`usb::usbmux::endpoint`]) says.
pub fn endpoint() -> std::net::SocketAddr {
    usb::usbmux::apple_endpoint()
}

/// [`endpoint`] for idevice.
pub fn muxd_addr() -> UsbmuxdAddr {
    UsbmuxdAddr::TcpSocket(endpoint())
}

/// A usbmux client on [`endpoint`] for the lockdownd probes.
pub fn probe_client() -> usb::usbmux::aio::UsbmuxClient {
    usb::usbmux::aio::UsbmuxClient::new(
        Some(endpoint()),
        usb::usbmux::aio::ident("Tetherly", usb::usbmux::KeyOrder::TypeFirst, usb::plist::Layout::Compact),
        std::time::Duration::from_secs(5),
    )
}

/// A usbmux connection to Apple's usbmux.
pub async fn muxd() -> Result<UsbmuxdConnection, idevice::IdeviceError> {
    muxd_addr().connect(0).await
}

pub async fn provider_for(udid: &str) -> Result<UsbmuxdProvider, String> {
    let mut c = muxd().await.map_err(err_text)?;
    let dev = c
        .get_devices()
        .await
        .map_err(err_text)?
        .into_iter()
        .find(|d| d.udid == udid && matches!(d.connection_type, Connection::Usb))
        .ok_or("Device is not connected via USB")?;
    Ok(dev.to_provider(muxd_addr(), LABEL))
}

#[derive(Default)]
pub struct RealBackend {
    pub paths: Option<Paths>,
    session: Option<DeveloperSession>,
    team_id: String,
    package: Option<Package>,
    bundle: Option<Bundle>,
    signer: Option<Signer>,
    original_id: String,
    mode: BundleIdMode,
    remote_dir: String,
}

impl RealBackend {
    pub fn new(paths: Paths) -> RealBackend {
        RealBackend { paths: Some(paths), ..Default::default() }
    }

    fn sess(&self) -> Result<&DeveloperSession, String> {
        self.session.as_ref().ok_or_else(|| "not signed in: no developer session".to_string())
    }

    fn bundle(&self) -> Result<Bundle, String> {
        self.bundle.clone().ok_or_else(|| "the package is not prepared".to_string())
    }

    /// The app and its extensions, as they are in the unpacked package.
    fn signable_bundles(&self) -> Result<Vec<Bundle>, String> {
        let all = self.bundle()?.collect_bundles_sorted().map_err(err_text)?;
        Ok(all.into_iter().filter(|b| matches!(b.bundle_type(), BundleType::App | BundleType::AppExtension)).collect())
    }
}

impl Backend for RealBackend {
    async fn prepare_package(&mut self, ipa_path: &Path, _t: &SessionTokens, mode: BundleIdMode) -> Result<IpaInfo, String> {
        let info = ipa::read_info(ipa_path)?;
        let package = Package::new(ipa_path.to_path_buf()).map_err(err_text)?;
        let bundle = package.get_package_bundle().map_err(err_text)?;
        self.original_id = info.bundle_id.clone();
        self.mode = mode;
        self.package = Some(package);
        self.bundle = Some(bundle);
        Ok(info)
    }

    async fn open_session(&mut self, t: &SessionTokens) -> Result<(), String> {
        let s = DeveloperSession::new(t.adsid.clone(), t.xcode_gs_token.clone(), AnisetteConfiguration::default()).await.map_err(err_text)?;
        let teams = s.qh_list_teams().await.map_err(err_text)?.teams;
        self.team_id = if teams.iter().any(|x| x.team_id == t.team_id) {
            t.team_id.clone()
        } else {
            teams.first().map(|x| x.team_id.clone()).ok_or("this Apple ID has no developer team")?
        };
        self.session = Some(s);
        Ok(())
    }

    async fn device_status(&mut self, d: &DeviceRef) -> Result<DeviceStatus, String> {
        // trust and lock first, from lockdownd's unpaired answers (no pair record involved)
        let c = probe_client();
        match linkprobe::probe::phone_state(&c, i64::from(d.device_id)).await {
            linkprobe::probe::CableState::Locked => return Err("PasswordProtected: the iPhone is locked".into()),
            linkprobe::probe::CableState::NotTrusted => return Err("UserDeniedPairing: the iPhone does not trust this PC".into()),
            _ => {}
        }
        let provider = provider_for(&d.udid).await?;
        let mut name = d.name.clone();
        let mut ios_version = None;
        if let Ok(mut lc) = LockdownClient::connect(&provider).await {
            if let Ok(v) = lc.get_value(Some("DeviceName"), None).await {
                if let Some(n) = v.as_string() {
                    name = n.to_string();
                    crate::devices::heard_name(&d.udid, n);
                }
            }
            if let Ok(v) = lc.get_value(Some("ProductVersion"), None).await {
                ios_version = v.as_string().map(str::to_string);
            }
        }
        let developer_mode = match AmfiClient::connect(&provider).await {
            Ok(mut a) => a.get_developer_mode_status().await.ok(),
            Err(_) => None,
        };
        Ok(DeviceStatus { name, ios_version, developer_mode })
    }

    async fn register_device(&mut self, d: &DeviceRef) -> Result<bool, String> {
        let s = self.sess()?;
        let team = self.team_id.clone();
        let udid = d.udid.clone();
        if s.qh_get_device(&team, &udid).await.map_err(err_text)?.is_some() {
            return Ok(false);
        }
        s.qh_add_device(&team, &d.name, &udid).await.map_err(err_text)?;
        Ok(true)
    }

    async fn ensure_certificate(&mut self) -> Result<CertInfo, String> {
        let data = self.paths.as_ref().ok_or("no data folder")?.data.clone();
        // the signing key is kept encrypted with DPAPI (a plaintext key.pem is migrated and removed)
        #[cfg(windows)]
        plume_core::set_key_store(Some(std::sync::Arc::new(crate::keystore::DpapiKeyStore::system(&data))));
        let cert = CertificateIdentity::new_with_session(self.sess()?, data, None, &self.team_id, false, None).await.map_err(err_text)?;
        let info = CertInfo { serial: cert.serial_number.clone(), reused: !cert.new };
        // the bundle id is decided in ensure_app_ids, when the team's App ID list is read
        self.signer = Some(Signer::new(Some(cert), SignerOptions::default()));
        Ok(info)
    }

    async fn ensure_app_ids(&mut self) -> Result<AppIds, String> {
        let bundle = self.bundle()?;
        let team = self.team_id.clone();
        let s = self.sess()?;
        let before: HashSet<String> = s.qh_list_app_ids(&team).await.map_err(err_text)?.app_ids.into_iter().map(|a| a.identifier).collect();
        // the team that already owns the plain id keeps it; every other team gets <id>.<TEAMID>
        let (suffixed, main_id) = bundleid::decide(self.mode, &before, &self.original_id, &team);
        let signer = self.signer.as_mut().ok_or("no signer")?;
        // an identifier set here is what modify_bundle swaps in for the app's id in the app and in
        // every extension (the share extension stays prefixed by the main id)
        signer.options.custom_identifier = Some(main_id.clone());
        signer.modify_bundle(&bundle, &Some(team.clone())).await.map_err(err_text)?;
        if suffixed {
            for b in bundle.collect_bundles_sorted().map_err(err_text)? {
                bundleid::rewrite_url_schemes(&b.bundle_dir().join("Info.plist"), &self.original_id, &main_id)?;
            }
        }
        let s = self.sess()?;
        let mut ids = Vec::new();
        let mut created = 0;
        for sub in self.signable_bundles()? {
            let exe = sub.get_executable().ok_or("bundle has no executable name")?;
            let macho = MachO::new(sub.bundle_dir().join(&exe)).map_err(err_text)?;
            let id = sub.get_bundle_identifier().ok_or("bundle has no identifier")?;
            let name = sub.get_bundle_name().unwrap_or_else(|| id.clone());
            s.qh_ensure_app_id(&team, &name, &id).await.map_err(err_text)?;
            if !before.contains(&id) {
                created += 1;
            }
            let app_id_id = s.qh_get_app_id(&team, &id).await.map_err(err_text)?.ok_or("Apple did not return the App ID that was just ensured")?.app_id_id;
            if let Some(e) = macho.entitlements().as_ref() {
                s.v1_request_capabilities_for_entitlements(&team, &id, e).await.map_err(err_text)?;
            }
            if let Some(groups) = macho.app_groups_for_entitlements() {
                let mut group_ids: Vec<String> = Vec::new();
                for g in groups.iter().filter(|g| g.starts_with("group.")) {
                    let n = format!("{g}.{team}");
                    group_ids.push(s.qh_ensure_app_group(&team, &n, &n).await.map_err(err_text)?.application_group);
                }
                let default_group = format!("group.{id}.{team}");
                if !group_ids.contains(&default_group) {
                    group_ids.push(s.qh_ensure_app_group(&team, &default_group, &default_group).await.map_err(err_text)?.application_group);
                }
                s.qh_assign_app_group(&team, &app_id_id, &group_ids).await.map_err(err_text)?;
            }
            ids.push(id);
        }
        // the app first, then its extensions
        let main = bundle.get_bundle_identifier();
        ids.sort_by_key(|i| Some(i) != main.as_ref());
        Ok(AppIds { bundle_ids: ids, created })
    }

    async fn fetch_profiles(&mut self) -> Result<ProfileInfo, String> {
        let team = self.team_id.clone();
        let mut files = Vec::new();
        let mut earliest: Option<std::time::SystemTime> = None;
        for sub in self.signable_bundles()? {
            let s = self.sess()?;
            let id = sub.get_bundle_identifier().ok_or("bundle has no identifier")?;
            let app_id_id = s.qh_get_app_id(&team, &id).await.map_err(err_text)?.ok_or("App ID missing")?.app_id_id;
            let profile = s.qh_get_profile(&team, &app_id_id).await.map_err(err_text)?.provisioning_profile.encoded_profile;
            std::fs::write(sub.bundle_dir().join("embedded.mobileprovision"), &profile).map_err(err_text)?;
            let mp = MobileProvision::load_with_bytes(profile.as_ref().to_vec()).map_err(err_text)?;
            let exp: std::time::SystemTime = (*mp.expiration_date()).into();
            earliest = Some(earliest.map_or(exp, |e| e.min(exp)));
            files.push(mp);
        }
        let count = files.len();
        self.signer.as_mut().ok_or("no signer")?.provisioning_files = files;
        let expires = DateTime::<Utc>::from(earliest.ok_or("no profiles")?);
        Ok(ProfileInfo { count, expires })
    }

    async fn sign(&mut self) -> Result<(), String> {
        let bundle = self.bundle()?;
        self.signer.as_ref().ok_or("no signer")?.sign_bundle(&bundle).await.map_err(err_text)
    }

    async fn upload(&mut self, d: &DeviceRef, on_bytes: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
        let dir: PathBuf = self.bundle()?.bundle_dir().clone();
        let name = dir.file_name().and_then(|n| n.to_str()).ok_or("bad app folder")?.to_string();
        let provider = provider_for(&d.udid).await?;
        let mut afc = AfcClient::connect(&provider).await.map_err(err_text)?;
        if afc.get_file_info(STAGING).await.is_err() {
            afc.mk_dir(STAGING).await.map_err(err_text)?;
        }
        let remote_root = format!("{STAGING}/{name}");
        afc.remove_all(&remote_root).await.ok(); // leftovers of an earlier try
        let (mut dirs, mut files, mut total) = (vec![remote_root.clone()], Vec::new(), 0u64);
        let mut stack = vec![(dir, remote_root.clone())];
        while let Some((local, remote)) = stack.pop() {
            for e in std::fs::read_dir(&local).map_err(err_text)? {
                let e = e.map_err(err_text)?;
                let child = format!("{remote}/{}", e.file_name().to_string_lossy());
                let ty = e.file_type().map_err(err_text)?;
                if ty.is_dir() {
                    dirs.push(child.clone());
                    stack.push((e.path(), child));
                } else if ty.is_file() {
                    let len = e.metadata().map_err(err_text)?.len();
                    total += len;
                    files.push((e.path(), child));
                }
            }
        }
        for d in &dirs {
            afc.mk_dir(d.clone()).await.ok();
        }
        let mut sent = 0u64;
        on_bytes(0, total);
        for (local, remote) in files {
            let data = std::fs::read(&local).map_err(err_text)?;
            let mut fd = afc.open(remote, AfcFopenMode::WrOnly).await.map_err(err_text)?;
            for chunk in data.chunks(1 << 20) {
                fd.write_entire(chunk).await.map_err(err_text)?;
                sent += chunk.len() as u64;
                on_bytes(sent, total);
            }
            fd.close().await.map_err(err_text)?;
        }
        on_bytes(total, total);
        self.remote_dir = remote_root;
        Ok(())
    }

    async fn install(&mut self, d: &DeviceRef, on_percent: &mut dyn FnMut(u8)) -> Result<(), String> {
        let provider = provider_for(&d.udid).await?;
        let mut ic = InstallationProxyClient::connect(&provider).await.map_err(err_text)?;
        let mut opts = plist::Dictionary::new();
        opts.insert("PackageType".into(), "Developer".into());
        let cell = std::cell::RefCell::new(on_percent);
        ic.upgrade_with_callback(
            self.remote_dir.clone(),
            Some(plist::Value::Dictionary(opts)),
            |(p, _): (u64, ())| {
                (cell.borrow_mut())(p.min(100) as u8);
                std::future::ready(())
            },
            (),
        )
        .await
        .map_err(err_text)
    }

    async fn uninstall(&mut self, d: &DeviceRef, bundle_id: &str) -> Result<(), String> {
        let provider = provider_for(&d.udid).await?;
        let mut ic = InstallationProxyClient::connect(&provider).await.map_err(err_text)?;
        ic.uninstall(bundle_id.to_string(), None).await.map_err(err_text)
    }

    async fn reveal_developer_mode(&mut self, d: &DeviceRef) -> Result<(), String> {
        let provider = provider_for(&d.udid).await?;
        let mut a = AmfiClient::connect(&provider).await.map_err(err_text)?;
        a.reveal_developer_mode_option_in_ui().await.map_err(err_text)
    }

    fn cleanup(&mut self) {
        self.signer = None;
        self.bundle = None;
        if let Some(p) = self.package.take() {
            p.remove_package_stage();
        }
    }
}
