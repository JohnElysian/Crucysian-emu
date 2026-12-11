//! Local image-service defaults from exact target resources, prepared once.
//! The store, billboard and alliance each use the defaults from the installed
//! client. No bundled assets or upstream fetches.
use crate::blocking_work::BlockingWork;
use anyhow::{Result, ensure};
use bytes::Bytes;
use crucysian_storage::Storage;
use image::{
    DynamicImage, ImageFormat,
    codecs::{dds::DdsDecoder, jpeg::JpegEncoder},
    imageops::FilterType,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Cursor, Read, Seek, SeekFrom},
    path::Path,
};

pub(crate) struct ClientMedia {
    storage: Storage,
    work: BlockingWork,
    banner: Bytes,
    billboard_advert: Bytes,
    alliance_default: BTreeMap<u32, Bytes>,
}

impl ClientMedia {
    pub(crate) fn prepare(client: &Path, storage: Storage, work: BlockingWork) -> Result<Self> {
        let (banner, image) = target_defaults(client)?;
        let mut alliance_default = BTreeMap::new();
        for size in [32, 64, 128, 256, 512, 1024] {
            let resized = image.resize_exact(size, size, FilterType::Triangle);
            let mut bytes = Cursor::new(Vec::new());
            resized.write_to(&mut bytes, ImageFormat::Png)?;
            alliance_default.insert(size, Bytes::from(bytes.into_inner()));
        }
        Ok(Self {
            storage,
            work,
            banner: Bytes::from(banner),
            billboard_advert: Bytes::from(billboard_advert(client)?),
            alliance_default,
        })
    }

    pub(crate) fn banner(&self, path: &str) -> Option<Bytes> {
        let value = path.strip_prefix("/Storebanner/")?.strip_suffix(".png")?;
        let (slot, language) = value.split_once('_')?;
        if !matches!(slot, "1" | "2" | "3")
            || language.len() != 2
            || !language.bytes().all(|b| b.is_ascii_alphabetic())
        {
            return None;
        }
        Some(self.banner.clone())
    }

    pub(crate) fn billboard_advert(&self) -> Bytes {
        self.billboard_advert.clone()
    }

    pub(crate) async fn alliance_logo(&self, alliance: u64, size: u32) -> Result<Option<Bytes>> {
        let Some(bytes) = self.alliance_default.get(&size).cloned() else {
            return Ok(None);
        };
        let storage = self.storage.clone();
        // A genuinely existing local alliance gets its default. Unknown IDs
        // remain missing, and are never assigned somebody else's logo.
        let exists = self
            .work
            .submit(move || storage.organization_owners(vec![alliance]))?
            .await??
            .iter()
            .any(|row| {
                u64::from(row.0) == alliance
                    && row.2 == crucysian_domain::ids::ALLIANCE_TYPE_ID as u32
            });
        Ok(exists.then_some(bytes))
    }
}

fn target_defaults(client: &Path) -> Result<(Vec<u8>, image::DynamicImage)> {
    // Target 00832.py uses Store_MarketingBox_03.png for an unconfigured
    // slot. Target 00593.py uses defaultAlliance.dds for a new alliance.
    let banner = resource(
        client,
        "resui01.stuff",
        22_364_184,
        49_600,
        "c5e57d4086bf9ad5a3f984629f7b585524b2b01d53ebbfa75c6fc9cd3c83bb93",
    )?;
    let logo = resource(
        client,
        "resui.stuff",
        241_149_283,
        65_664,
        "2d425a12b7a55437b2ea63bb6436d0353a3804b6c0ecf59a1d39efbf237b81a2",
    )?;
    let image = default_logo(&logo)?;
    Ok((banner, image))
}

fn billboard_advert(client: &Path) -> Result<Vec<u8>> {
    // Graphic 2046's own AdvertMap in 360229 is quafe.dds. The web route
    // supplies a still JPEG like the original advert delivery.
    let quafe = resource(
        client,
        "resTextures.stuff",
        47_197_722,
        87_536,
        "fd0a04bb1457bbffb7ef7aea12d03d2ddbec6f50ebb329c19655c18c5494f5ef",
    )?;
    let poster = DynamicImage::from_decoder(DdsDecoder::new(quafe.as_slice())?)?.into_rgb8();
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, 90).encode_image(&poster)?;
    Ok(bytes)
}

fn default_logo(dds: &[u8]) -> Result<image::DynamicImage> {
    // The pinned target default is uncompressed 128x128 BGRA8, not a DXT
    // texture. DDS_PIXELFORMAT masks specify the channels (Microsoft DDS spec).
    ensure!(dds.len() == 128 + 128 * 128 * 4, "invalid stock DDS size");
    let word = |at| u32::from_le_bytes(dds[at..at + 4].try_into().expect("bounded header"));
    for (at, expected) in [
        (0, 0x20534444),
        (4, 124),
        (12, 128),
        (16, 128),
        (76, 32),
        (80, 0x41),
        (84, 0),
        (88, 32),
        (92, 0x00ff0000),
        (96, 0x0000ff00),
        (100, 0x000000ff),
        (104, 0xff000000),
    ] {
        ensure!(word(at) == expected, "unexpected stock DDS format");
    }
    let mut rgba = dds[128..].to_vec();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let image = image::RgbaImage::from_raw(128, 128, rgba)
        .ok_or_else(|| anyhow::anyhow!("invalid stock logo pixels"))?;
    Ok(image::DynamicImage::ImageRgba8(image))
}

fn resource(
    client: &Path,
    archive: &str,
    offset: u64,
    length: usize,
    expected: &str,
) -> Result<Vec<u8>> {
    let mut file = std::fs::File::open(client.join(archive))?;
    ensure!(
        file.metadata()?.len() >= offset + length as u64,
        "Target image resource is truncated"
    );
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes)?;
    ensure!(
        crucysian_domain::compatibility::sha256_matches_hex(
            &Sha256::digest(&bytes).into(),
            expected
        ),
        "Target image resource hash mismatch in {archive}"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "explicit local target-resource hash and decoder interoperability check"]
    fn installed_target_media_decode() -> Result<()> {
        let client = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../Client");
        let (banner, logo) = target_defaults(&client)?;
        let banner = image::load_from_memory_with_format(&banner, ImageFormat::Png)?;
        ensure!(
            banner.width() > 0 && banner.height() > 0,
            "empty stock banner"
        );
        ensure!(
            logo.width() == 128 && logo.height() == 128,
            "unexpected stock logo dimensions"
        );
        let advert =
            image::load_from_memory_with_format(&billboard_advert(&client)?, ImageFormat::Jpeg)?;
        assert_eq!((advert.width(), advert.height()), (256, 256));
        let mut output = Cursor::new(Vec::new());
        logo.resize_exact(256, 256, FilterType::Triangle)
            .write_to(&mut output, ImageFormat::Png)?;
        let decoded = image::load_from_memory_with_format(output.get_ref(), ImageFormat::Png)?;
        ensure!(
            decoded.width() == 256 && decoded.height() == 256,
            "invalid logo projection"
        );
        Ok(())
    }
}
