//! Bounded upload and serving of the client's own rendered portrait JPEG.
//! Requires `image` 0.25 with default features disabled and `jpeg` enabled.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use crucysian_protocol::{Graph, Value, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::{
    Storage,
    portrait_images::{MAX_PORTRAIT_JPEG_BYTES, PortraitAvailability},
};
use image::{
    GenericImageView, ImageFormat, ImageReader, codecs::jpeg::JpegEncoder, imageops::FilterType,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub const PORTRAIT_UPLOAD_METHODS: &[&str] = &["Upload"];
/// `[limits] portrait_cache_bytes` and `portrait_cache_entries`.
fn cache_limits() -> (usize, usize) {
    let limits = &crate::limits::current().0;
    (limits.portrait_cache_bytes, limits.portrait_cache_entries)
}
const LOGIN_HOOK: &[u8] = include_bytes!("../portrait_upload/login_hook.py");
const LOGIN_PROOF: &[u8] = include_bytes!("../portrait_upload/login_proof.marshal");
const LOGIN_HOOK_SHA256: &str = "cb3b03f31c2ea9f9fa4e2ecf90ee6a771d6cc6eaee13e7e895f14cc43f67be7f";
const LOGIN_PROOF_SHA256: &str = "8b84d3a04f71e318721286926b4934e07b4c3edf8d9fea23088033cf98ad2c39";

/// Reviewed target-compiled eval code: installs the portrait-only hook and
/// returns the exact existing `macho.version` GPS proof result.
pub fn login_proof() -> Result<&'static [u8]> {
    ensure!(
        LOGIN_HOOK.len() <= 32768
            && LOGIN_PROOF.len() <= 8192
            && crucysian_domain::compatibility::sha256_matches_hex(
                &Sha256::digest(LOGIN_HOOK).into(),
                LOGIN_HOOK_SHA256
            )
            && crucysian_domain::compatibility::sha256_matches_hex(
                &Sha256::digest(LOGIN_PROOF).into(),
                LOGIN_PROOF_SHA256
            ),
        "unreviewed portrait login proof"
    );
    Ok(LOGIN_PROOF)
}
#[derive(Clone)]
pub struct PortraitUploadService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    cache: Arc<Mutex<PortraitCache>>,
    npc: Option<Arc<NpcPortraits>>,
}
struct NpcPortraits {
    root: PathBuf,
    owners: Arc<crate::owner_service::OwnerService>,
}
pub enum PortraitResponse {
    Missing,
    Pending,
    Ready(Bytes),
}
#[derive(Default)]
struct PortraitCache {
    entries: BTreeMap<(u64, u32), (u64, Bytes)>,
    order: VecDeque<(u64, u32)>,
    bytes: usize,
}
impl PortraitCache {
    fn get(&mut self, key: (u64, u32), revision: u64) -> Option<Bytes> {
        let value = self
            .entries
            .get(&key)
            .filter(|(version, _)| *version == revision)
            .map(|(_, bytes)| bytes.clone())?;
        self.order.retain(|item| *item != key);
        self.order.push_back(key);
        Some(value)
    }
    fn insert(&mut self, key: (u64, u32), revision: u64, value: Bytes) {
        if let Some((_, old)) = self.entries.remove(&key) {
            self.bytes -= old.len();
        }
        self.order.retain(|item| *item != key);
        let (max_bytes, max_entries) = cache_limits();
        if value.len() > max_bytes {
            return;
        }
        while self.entries.len() >= max_entries || self.bytes + value.len() > max_bytes
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old)) = self.entries.remove(&oldest) {
                self.bytes -= old.len();
            }
        }
        self.bytes += value.len();
        self.entries.insert(key, (revision, value));
        self.order.push_back(key);
    }
}
impl PortraitUploadService {
    pub fn new(storage: Storage, work: BlockingWork, strings: Arc<[Vec<u8>]>) -> Result<Self> {
        // Validate the actual GPS hook during composition too, so a source or
        // artifact mismatch fails preflight before listeners are opened.
        login_proof()?;
        ensure!(
            crucysian_domain::compatibility::matches_target_marshal_table(&strings),
            "portrait upload marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            cache: Arc::new(Mutex::new(PortraitCache::default())),
            npc: None,
        })
    }

    /// Explicit local cosmetic seed. Identity still comes from the target owner
    /// catalog. Files are immutable for this server run and are read lazily on
    /// bounded workers; no directory scan, asset copy or upstream request.
    pub(crate) fn with_npc_portraits(
        mut self, root: Option<&Path>, owners: Arc<crate::owner_service::OwnerService>,
    ) -> Result<Self> {
        if let Some(root) = root {
            std::fs::create_dir_all(root).context("Cannot create NPC portrait folder")?;
            let root = root.canonicalize().context("NPC portrait folder is missing")?;
            ensure!(root.is_dir(), "NPC portrait path is not a folder");
            self.npc = Some(Arc::new(NpcPortraits { root, owners }));
        }
        Ok(self)
    }

    /// Call from the HTTP route without blocking its async executor. None is a real missing image.
    pub async fn get_jpeg(&self, character_id: u64, size: u32) -> Result<PortraitResponse> {
        ensure!(
            matches!(size, 32 | 64 | 100 | 128 | 256 | 512 | 1024),
            "unsupported portrait size"
        );
        let db = self.storage.clone();
        let cache = Arc::clone(&self.cache);
        let npc = self.npc.clone();
        self.work
            .submit(move || {
                if let Some(npc) = npc.as_ref().filter(|npc| matches!(
                    npc.owners.static_contact_owner(character_id),
                    Some(crate::owner_service::StaticContactOwner::Character)
                )) {
                    if let Some(hit) = cache.lock().ok().and_then(|mut c| c.get((character_id, size), 0)) {
                        return Ok(PortraitResponse::Ready(hit));
                    }
                    let Some(bytes) = local_npc_portrait(&npc.root, character_id, size)? else {
                        return Ok(PortraitResponse::Missing);
                    };
                    if let Ok(mut cache) = cache.lock() {
                        cache.insert((character_id, size), 0, bytes.clone());
                    }
                    return Ok(PortraitResponse::Ready(bytes));
                }
                let current_revision = match db.client_portrait_availability(character_id)? {
                    PortraitAvailability::Missing => return Ok(PortraitResponse::Missing),
                    PortraitAvailability::Pending => return Ok(PortraitResponse::Pending),
                    PortraitAvailability::Ready(revision) => revision,
                };
                if let Ok(mut cache) = cache.lock() {
                    if let Some(hit) = cache.get((character_id, size), current_revision) {
                        return Ok(PortraitResponse::Ready(hit));
                    }
                }
                let (revision, original) = db
                    .client_portrait(character_id)?
                    .context("ready portrait disappeared")?;
                let image = decode_portrait(&original)?;
                let original = Bytes::from(original);
                if let Ok(mut cache) = cache.lock() {
                    cache.insert((character_id, 512), revision, original.clone());
                }
                if size == 512 {
                    return Ok(PortraitResponse::Ready(original));
                }
                let resized = image
                    .resize_exact(size, size, FilterType::Triangle)
                    .to_rgb8();
                let mut bytes = Vec::new();
                JpegEncoder::new_with_quality(&mut bytes, 85).encode_image(&resized)?;
                ensure!(
                    bytes.len() <= MAX_PORTRAIT_JPEG_BYTES,
                    "derived portrait exceeds limit"
                );
                let bytes = Bytes::from(bytes);
                if let Ok(mut cache) = cache.lock() {
                    cache.insert((character_id, size), revision, bytes.clone());
                }
                Ok(PortraitResponse::Ready(bytes))
            })?
            .await?
    }
}

fn local_npc_portrait(root: &Path, character: u64, size: u32) -> Result<Option<Bytes>> {
    // Prefer an existing size; otherwise derive it from the full capture.
    for source_size in [size, 512] {
        let candidate = root.join(format!("{character}_{source_size}.jpg"));
        let path = match candidate.canonicalize() {
            Ok(path) => path,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        ensure!(path.starts_with(root), "NPC portrait escapes its configured folder");
        let mut bytes = Vec::new();
        std::fs::File::open(path)?.take(MAX_PORTRAIT_JPEG_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        let image = decode_square_jpeg(&bytes, source_size)?;
        if source_size == size {
            return Ok(Some(Bytes::from(bytes)));
        }
        let resized = image.resize_exact(size, size, FilterType::Triangle).to_rgb8();
        bytes.clear();
        JpegEncoder::new_with_quality(&mut bytes, 85).encode_image(&resized)?;
        ensure!(bytes.len() <= MAX_PORTRAIT_JPEG_BYTES, "derived NPC portrait exceeds limit");
        return Ok(Some(Bytes::from(bytes)));
    }
    Ok(None)
}
impl ServiceHandler for PortraitUploadService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "portrait session authority mismatch"
            );
            let graph = request.graph();
            ensure!(
                crate::bulk_service::ascii(graph, request.method(), &self.strings)? == b"Upload",
                "unsupported portrait method"
            );
            if let Some(kw) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kw),Some(Value::Dict(v)) if v.is_empty()),
                    "portrait upload takes no keywords"
                );
            }
            let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
                anyhow::bail!("invalid portrait arguments")
            };
            ensure!(
                args.len() == 2,
                "portrait upload requires character and JPEG"
            );
            let character = crate::bulk_service::integer(
                graph.nodes.get(args[0]).context("missing character")?,
            )?;
            ensure!(character > 0, "invalid portrait character");
            let jpeg = resolve_bytes(graph, args[1], &self.strings)?;
            ensure!(
                !jpeg.is_empty() && jpeg.len() <= MAX_PORTRAIT_JPEG_BYTES,
                "portrait upload byte limit"
            );
            let jpeg = jpeg.to_vec();
            let db = self.storage.clone();
            let cache = Arc::clone(&self.cache);
            let account = session.account().id;
            let session_id = session.session_id();
            self.work
                .submit(move || -> Result<()> {
                    let capture =
                        db.capture_client_portrait_upload(account, character as u64, session_id)?;
                    decode_portrait(&jpeg)?;
                    let bytes = Bytes::from(jpeg);
                    let revision = db.store_client_portrait(
                        account,
                        character as u64,
                        bytes.to_vec(),
                        capture,
                    )?;
                    if let Ok(mut cache) = cache.lock() {
                        cache.insert((character as u64, 512), revision, bytes);
                    }
                    Ok(())
                })?
                .await??;
            Ok(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Bool(true)],
            }))
        })
    }
}
fn decode_portrait(jpeg: &[u8]) -> Result<image::DynamicImage> {
    decode_square_jpeg(jpeg, 512)
}
fn decode_square_jpeg(jpeg: &[u8], size: u32) -> Result<image::DynamicImage> {
    ensure!(matches!(size, 32 | 64 | 100 | 128 | 256 | 512 | 1024), "unsupported portrait size");
    ensure!(
        jpeg.len() <= MAX_PORTRAIT_JPEG_BYTES
            && jpeg.starts_with(&[0xff, 0xd8])
            && jpeg.ends_with(&[0xff, 0xd9]),
        "invalid portrait JPEG envelope"
    );
    let mut reader = ImageReader::with_format(Cursor::new(jpeg), ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(size);
    limits.max_image_height = Some(size);
    limits.max_alloc = Some(8 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().context("invalid portrait JPEG")?;
    ensure!(
        image.dimensions() == (size, size),
        "portrait dimensions do not match the requested capture"
    );
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_mirror_resizes_real_jpegs_and_rejects_invalid_captures() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 85)
            .encode_image(&image::RgbImage::new(512, 512))?;
        let path = root.join("3019371_512.jpg");
        std::fs::write(&path, &jpeg)?;
        let small = local_npc_portrait(&root, 3019371, 128)?.context("derived JPEG")?;
        let agent = local_npc_portrait(&root, 3019371, 100)?.context("agent list JPEG")?;
        assert_eq!(decode_square_jpeg(&agent, 100)?.dimensions(), (100, 100));
        assert!(decode_portrait(&agent).is_err());
        assert_eq!(decode_square_jpeg(&small, 128)?.dimensions(), (128, 128));
        assert_eq!(local_npc_portrait(&root, 3019371, 512)?.unwrap().as_ref(), jpeg);
        assert!(local_npc_portrait(&root, 3019412, 256)?.is_none());
        assert!(decode_portrait(&small).is_err()); // Player uploads remain 512x512.
        std::fs::write(&path, vec![0; MAX_PORTRAIT_JPEG_BYTES + 1])?;
        assert!(local_npc_portrait(&root, 3019371, 256).is_err());
        Ok(())
    }
}
