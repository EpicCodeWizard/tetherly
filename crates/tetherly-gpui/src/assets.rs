//! The exe's own files (assets/, embedded by build.rs) ahead of gpui-kit's bundled icons.

use std::borrow::Cow;

use gpui_kit::{AssetSource, SharedString};

mod table {
    include!(concat!(env!("OUT_DIR"), "/assets.rs"));
}

pub struct Assets;

impl Assets {
    /// A file under assets/ by its relative path (`fonts/SF-Pro-Text-Regular.otf`).
    pub fn get(path: &str) -> Option<&'static [u8]> {
        let files = table::FILES;
        files.binary_search_by(|(p, _)| (*p).cmp(path)).ok().map(|i| files[i].1)
    }

    /// Every embedded file whose path starts with `prefix`.
    pub fn under(prefix: &str) -> impl Iterator<Item = (&'static str, &'static [u8])> + '_ {
        table::FILES.iter().copied().filter(move |(p, _)| p.starts_with(prefix))
    }
}

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        match Self::get(path) {
            Some(b) => Ok(Some(Cow::Borrowed(b))),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        let mut out: Vec<SharedString> = Self::under(path).map(|(p, _)| SharedString::new_static(p)).collect();
        out.extend(gpui_kit::assets::Assets.list(path)?);
        Ok(out)
    }
}
