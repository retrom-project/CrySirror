//! CrySirror's archive format registry.
//! Archive storage, budgets, transforms, keys and mounts are shared APIs.
#![forbid(unsafe_code)]
#[cfg(feature = "all-formats")]
mod audio;
#[cfg(feature = "all-formats")]
pub mod lilim_animation;
#[cfg(feature = "all-formats")]
pub mod ald_catalog;
#[cfg(feature = "all-formats")]
pub mod alice_message_log;
#[cfg(feature = "all-formats")]
pub mod cmvs_image;
#[cfg(feature = "all-formats")]
pub mod qnt;
mod common;
#[cfg(feature = "all-formats")]
mod files;
#[cfg(feature = "all-formats")]
pub use audio::{audio_format_ids, register_audio};
#[cfg(feature = "all-formats")]
pub use files::{file_format_ids, register_files};
mod images;
#[cfg(feature = "all-formats")]
mod malie_dzi;
#[cfg(feature = "all-formats")]
pub mod images_a;
#[cfg(feature = "all-formats")]
pub mod images_b;
pub mod images_c;
#[cfg(feature = "all-formats")]
pub mod images_d;
mod legacy;
#[cfg(feature = "all-formats")]
pub use legacy::decode_cotopha_context;
#[cfg(feature = "all-formats")]
pub mod livemaker;
#[cfg(feature = "all-formats")]
pub mod minori;
#[cfg(feature = "all-formats")]
mod nscripter;
#[cfg(feature = "all-formats")]
mod psarc;
#[cfg(feature = "all-formats")]
mod simple;
#[cfg(feature = "all-formats")]
mod xp3;
pub use images::{image_format_ids, register_images};
#[cfg(feature = "all-formats")]
pub use nscripter::{FilenameEncoding, Nscripter};
#[cfg(feature = "all-formats")]
pub use simple::{BgiArc, MajiroArc};
#[cfg(feature = "all-formats")]
pub use xp3::Xp3;

/// Install concrete archive parsers. The reviewed inventory records native
/// variant/evidence limits separately; an ID never substitutes for a parser.
pub fn register(registry: &mut crysirror_resource::FormatRegistry) -> anyhow::Result<()> {
    #[cfg(feature = "all-formats")]
    {
        registry.register(std::sync::Arc::new(lilim_animation::AbmFrames))?;
        registry.register(std::sync::Arc::new(minori::MinoriPaz))?;
        registry.register(std::sync::Arc::new(psarc::Psarc))?;
        registry.register(std::sync::Arc::new(BgiArc))?;
        registry.register(std::sync::Arc::new(MajiroArc))?;
        registry.register(std::sync::Arc::new(Nscripter::sar()))?;
        registry.register(std::sync::Arc::new(Nscripter::nsa()))?;
        registry.register(std::sync::Arc::new(Xp3))?;
        registry.register(std::sync::Arc::new(livemaker::Vf))?;
    }
    for format in legacy::formats() {
        registry.register(std::sync::Arc::new(LegacyFormat(format)))?;
    }
    Ok(())
}
/// IDs of the table-driven legacy archive plugins installed by `register`.
pub fn legacy_archive_ids() -> Vec<&'static str> {
    legacy::formats().map(|f| f.id).collect()
}
/// Look up one legacy archive plugin by its upstream decoder ID.
pub fn legacy_archive(id: &str) -> Option<std::sync::Arc<dyn crysirror_resource::ArchiveFormat>> {
    legacy::formats()
        .find(|f| f.id == id)
        .map(|f| std::sync::Arc::new(LegacyFormat(f)) as _)
}
struct LegacyFormat(&'static legacy::Legacy);
impl crysirror_resource::ArchiveFormat for LegacyFormat {
    fn id(&self) -> &'static str {
        self.0.id
    }
    fn probe(
        &self,
        source: &dyn crysirror_core::service::AssetReader,
    ) -> anyhow::Result<crysirror_resource::Probe> {
        self.0.probe(source)
    }
    fn open(
        &self,
        source: std::sync::Arc<dyn crysirror_core::service::AssetReader>,
        context: &crysirror_resource::DecodeContext,
    ) -> anyhow::Result<Box<dyn crysirror_resource::Archive>> {
        self.0.open(source, context)
    }
}

#[cfg(feature = "all-formats")]
pub mod alk;

#[cfg(feature = "all-formats")]
pub mod alice_audio_metadata;
