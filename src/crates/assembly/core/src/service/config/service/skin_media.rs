//! Host-owned skin assets. A transfer never accepts a file path or stores
//! payload bytes in preferences. Only the selected skin can request playback.

use super::ConfigService;
use crate::service::config::{MAX_SKIN_IMAGE_BYTES, MAX_SKIN_VIDEO_BYTES};
use crate::util::errors::{OpenBitFunError, OpenBitFunResult};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use openbitfun_config_contracts::custom_theme::{skin_image_digest, skin_video_digest};
use openbitfun_services_core::json_store::JsonFileStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;

const CHUNK: usize = 384 * 1024;
const UPLOAD_IDLE: Duration = Duration::from_secs(120);
const UNKNOWN_UPLOAD: &str = "Unknown or expired skin media upload";
const INVALID_VIDEO: &str = "Choose a valid MP4 or WebM video with a video track";
const INVALID_OFFSET: &str = "Invalid skin video chunk offset";
const INTEGRITY: &str = "Saved skin video failed its integrity check";

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SkinMediaTransferRequest {
    Begin {
        total_bytes: usize,
    },
    Append {
        upload_id: String,
        offset: usize,
        content_base64: String,
    },
    Finish {
        upload_id: String,
    },
    Cancel {
        upload_id: String,
    },
    Read {
        src: String,
        offset: usize,
    },
}

#[derive(Clone, Copy)]
pub(super) enum StoredMedia {
    Image,
    Video,
}

impl StoredMedia {
    pub(super) const fn unavailable(self) -> &'static str {
        match self {
            Self::Image => "The selected skin image is unavailable on this device",
            Self::Video => "The selected skin video is unavailable on this device",
        }
    }

    async fn directory(self, service: &ConfigService, create: bool) -> OpenBitFunResult<PathBuf> {
        let dir = service.user_data_dir().await.join(match self {
            Self::Image => "skin-images",
            Self::Video => "skin-videos",
        });
        if create {
            fs::create_dir_all(&dir)
                .await
                .map_err(|_| OpenBitFunError::io("Unable to create skin media storage"))?;
        }
        if !fs::symlink_metadata(&dir)
            .await
            .is_ok_and(|meta| meta.is_dir())
        {
            return Err(OpenBitFunError::io(self.unavailable()));
        }
        Ok(dir)
    }

    pub(super) async fn require(
        self,
        service: &ConfigService,
        src: &str,
    ) -> OpenBitFunResult<PathBuf> {
        let (digest, max) = match self {
            Self::Image => (skin_image_digest(src), MAX_SKIN_IMAGE_BYTES),
            Self::Video => (skin_video_digest(src), MAX_SKIN_VIDEO_BYTES),
        };
        let digest = digest.ok_or_else(|| OpenBitFunError::validation("Invalid skin media ID"))?;
        let path = self.directory(service, false).await?.join(digest);
        if !fs::symlink_metadata(&path)
            .await
            .is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= max as u64)
        {
            return Err(OpenBitFunError::io(self.unavailable()));
        }
        Ok(path)
    }

    pub(super) async fn save(
        self,
        service: &ConfigService,
        bytes: Vec<u8>,
    ) -> OpenBitFunResult<String> {
        let (prefix, max) = match self {
            Self::Image => ("skin-image", MAX_SKIN_IMAGE_BYTES),
            Self::Video => ("skin-video", MAX_SKIN_VIDEO_BYTES),
        };
        if bytes.len() > max {
            return Err(OpenBitFunError::validation(
                "Skin images must be at most 4 MiB and videos at most 32 MiB",
            ));
        }
        let (digest, bytes) = spawn_blocking(move || {
            match self {
                Self::Image => {
                    super::skin_image::validate_image(&bytes, true)?;
                }
                Self::Video => {
                    video_mime(&bytes)?;
                }
            }
            Ok::<_, OpenBitFunError>((hex::encode(Sha256::digest(&bytes)), bytes))
        })
        .await
        .map_err(|_| OpenBitFunError::io("Unable to validate skin media"))??;
        let path = self.directory(service, true).await?.join(&digest);
        JsonFileStore
            .write_bytes_atomic_strict(&path, bytes)
            .await
            .map_err(|_| OpenBitFunError::io("Unable to save skin media"))?;
        Ok(format!("{prefix}:{digest}"))
    }
}

struct Upload {
    total: usize,
    bytes: Vec<u8>,
    last_activity: Instant,
}

#[derive(Default)]
struct Uploads {
    active: BTreeMap<String, Upload>,
    sweeping: bool,
}

#[derive(Default)]
pub(super) struct Transfers {
    uploads: Arc<Mutex<Uploads>>,
    videos: Mutex<VecDeque<VideoIndex>>,
}

impl Transfers {
    async fn begin(&self, total: usize) -> OpenBitFunResult<Value> {
        if !(1..=MAX_SKIN_VIDEO_BYTES).contains(&total) {
            return Err(OpenBitFunError::validation(
                "Choose a nonempty file up to 32 MiB",
            ));
        }
        let mut uploads = self.uploads.lock().await;
        // Account for every announced byte so concurrent requests cannot
        // reserve an unbounded number of 32 MiB buffers on the executing host.
        let pending: usize = uploads.active.values().map(|entry| entry.total).sum();
        if uploads.active.len() >= 3 || pending + total > 2 * MAX_SKIN_VIDEO_BYTES {
            return Err(OpenBitFunError::validation(
                "Finish or cancel another skin media upload first",
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        uploads.active.insert(
            id.clone(),
            Upload {
                total,
                bytes: Vec::with_capacity(total),
                last_activity: Instant::now(),
            },
        );
        // A disconnected controller may never send cancel. Use just one
        // short-lived sweeper, with no reference keeping the host alive.
        if !uploads.sweeping {
            uploads.sweeping = true;
            let weak = Arc::downgrade(&self.uploads);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(UPLOAD_IDLE).await;
                    let Some(pool) = weak.upgrade() else {
                        return;
                    };
                    let mut uploads = pool.lock().await;
                    uploads
                        .active
                        .retain(|_, entry| entry.last_activity.elapsed() < UPLOAD_IDLE);
                    if uploads.active.is_empty() {
                        uploads.sweeping = false;
                        return;
                    }
                }
            });
        }
        Ok(json!({"uploadId":id}))
    }

    async fn append(&self, id: &str, offset: usize, encoded: &str) -> OpenBitFunResult<Value> {
        if encoded.is_empty() || encoded.len() > CHUNK * 4 / 3 {
            return Err(OpenBitFunError::validation(
                "Send a skin media chunk of 1 byte to 384 KiB",
            ));
        }
        let mut uploads = self.uploads.lock().await;
        let entry = uploads
            .active
            .get_mut(id)
            .ok_or_else(|| OpenBitFunError::validation(UNKNOWN_UPLOAD))?;
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|_| OpenBitFunError::validation("Invalid base64 skin media chunk"))?;
        if offset != entry.bytes.len() || bytes.len() > entry.total - entry.bytes.len() {
            return Err(OpenBitFunError::validation(
                "Skin media upload offset or length mismatch",
            ));
        }
        entry.bytes.extend_from_slice(&bytes);
        entry.last_activity = Instant::now();
        Ok(json!({"offset":entry.bytes.len()}))
    }
}

impl ConfigService {
    pub(crate) async fn require_skin_video(&self, src: &str) -> OpenBitFunResult<PathBuf> {
        StoredMedia::Video.require(self, src).await
    }

    pub(crate) async fn save_skin_video(&self, bytes: Vec<u8>) -> OpenBitFunResult<String> {
        StoredMedia::Video.save(self, bytes).await
    }

    pub(super) async fn check_selected_skin_media(&self, src: &str) -> OpenBitFunResult<()> {
        let manager = self.manager.read().await;
        let preferences = &manager.get_config().appearance;
        let selected = preferences
            .custom_themes()
            .find(|theme| theme.id == preferences.selection)
            .and_then(|theme| theme.skin);
        if !selected.is_some_and(|skin| skin.uses_image(src) || skin.uses_video(src)) {
            return Err(OpenBitFunError::validation(
                "Only the current skin's media can be read",
            ));
        }
        Ok(())
    }

    pub async fn skin_media_transfer(
        &self,
        request: SkinMediaTransferRequest,
    ) -> OpenBitFunResult<Value> {
        use SkinMediaTransferRequest::*;
        match request {
            Begin { total_bytes } => self.skin_media.begin(total_bytes).await,
            Append {
                upload_id,
                offset,
                content_base64,
            } => {
                self.skin_media
                    .append(&upload_id, offset, &content_base64)
                    .await
            }
            Finish { upload_id } => {
                // Keep the upload budget reserved through validation and publication.
                let mut uploads = self.skin_media.uploads.lock().await;
                let upload = uploads
                    .active
                    .remove(&upload_id)
                    .ok_or_else(|| OpenBitFunError::validation(UNKNOWN_UPLOAD))?;
                if upload.bytes.len() != upload.total {
                    return Err(OpenBitFunError::validation(
                        "Skin media upload is incomplete",
                    ));
                }
                let (kind, src) = if image::guess_format(&upload.bytes).is_ok() {
                    ("image", self.save_skin_image(upload.bytes).await?)
                } else {
                    ("video", self.save_skin_video(upload.bytes).await?)
                };
                Ok(json!({"kind":kind, "src":src}))
            }
            Cancel { upload_id } => {
                self.skin_media
                    .uploads
                    .lock()
                    .await
                    .active
                    .remove(&upload_id);
                Ok(json!({}))
            }
            Read { src, offset } => self.read_skin_video(&src, offset).await,
        }
    }
}

// Verify a whole file on first use. At most three tiny indexes stay resident
// (one per visible region). A later replacement must still match every chunk.
struct VideoIndex {
    src: String,
    mime: &'static str,
    len: usize,
    hashes: Vec<[u8; 32]>,
}

impl VideoIndex {
    fn build(path: &Path, src: String) -> OpenBitFunResult<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| {
                file.take(MAX_SKIN_VIDEO_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
            })
            .map_err(|_| OpenBitFunError::io(StoredMedia::Video.unavailable()))?;
        if bytes.len() > MAX_SKIN_VIDEO_BYTES
            || skin_video_digest(&src) != Some(hex::encode(Sha256::digest(&bytes)).as_str())
        {
            return Err(OpenBitFunError::io(INTEGRITY));
        }
        Ok(Self {
            src,
            mime: video_mime(&bytes)?,
            len: bytes.len(),
            hashes: bytes
                .chunks(CHUNK)
                .map(|b| Sha256::digest(b).into())
                .collect(),
        })
    }
}

impl ConfigService {
    async fn read_skin_video(&self, src: &str, offset: usize) -> OpenBitFunResult<Value> {
        if offset >= MAX_SKIN_VIDEO_BYTES || offset % CHUNK != 0 {
            return Err(OpenBitFunError::validation(INVALID_OFFSET));
        }
        self.check_selected_skin_media(src).await?;
        let path = self.require_skin_video(src).await?;
        let (mime, len, expected) = {
            // Serialize initial verification to bound scratch memory even
            // when all three regions request distinct videos simultaneously.
            let mut indexes = self.skin_media.videos.lock().await;
            if !indexes.iter().any(|entry| entry.src == src) {
                let path = path.clone();
                let src = src.to_owned();
                let index = spawn_blocking(move || VideoIndex::build(&path, src))
                    .await
                    .map_err(|_| OpenBitFunError::io(INTEGRITY))??;
                indexes.push_front(index);
                indexes.truncate(3);
            }
            let index = indexes
                .iter()
                .find(|entry| entry.src == src)
                .expect("just inserted");
            let expected = *index
                .hashes
                .get(offset / CHUNK)
                .ok_or_else(|| OpenBitFunError::validation(INVALID_OFFSET))?;
            (index.mime, index.len, expected)
        };
        let unavailable = |_| OpenBitFunError::io(StoredMedia::Video.unavailable());
        let mut file = fs::File::open(path).await.map_err(unavailable)?;
        if file.metadata().await.map_err(unavailable)?.len() != len as u64 {
            return Err(OpenBitFunError::io(INTEGRITY));
        }
        file.seek(std::io::SeekFrom::Start(offset as u64))
            .await
            .map_err(unavailable)?;
        let mut bytes = vec![0; CHUNK.min(len - offset)];
        file.read_exact(&mut bytes).await.map_err(unavailable)?;
        if <[u8; 32]>::from(Sha256::digest(&bytes)) != expected {
            return Err(OpenBitFunError::io(INTEGRITY));
        }
        self.check_selected_skin_media(src).await?;
        let end = offset + bytes.len();
        Ok(
            json!({"mime":mime, "contentBase64":STANDARD.encode(bytes), "nextOffset":(end < len).then_some(end)}),
        )
    }
}

// Inspect bounded container records, not file extensions or arbitrary byte
// substrings. Decoding and codec support remain the platform player's job.
type Record<'a> = (&'a [u8], &'a [u8]);
type NextRecord = for<'a> fn(&mut &'a [u8]) -> Option<Record<'a>>;

fn contains(mut data: &[u8], next: NextRecord, id: &[u8], matches: impl Fn(&[u8]) -> bool) -> bool {
    while let Some((kind, payload)) = next(&mut data) {
        if kind == id && matches(payload) {
            return true;
        }
    }
    false
}

fn mp4_box<'a>(data: &mut &'a [u8]) -> Option<Record<'a>> {
    let size = u32::from_be_bytes(data.get(..4)?.try_into().ok()?);
    let kind = data.get(4..8)?;
    let (header, len) = match size {
        0 => (8, data.len()),
        1 => (
            16,
            usize::try_from(u64::from_be_bytes(data.get(8..16)?.try_into().ok()?)).ok()?,
        ),
        _ => (8, size as usize),
    };
    let body = data.get(header..len)?;
    *data = &data[len..];
    Some((kind, body))
}

fn mp4(mut data: &[u8]) -> Option<()> {
    let (kind, brands) = mp4_box(&mut data)?;
    if kind != b"ftyp"
        || brands.len() < 8
        || brands.len() % 4 != 0
        || !brands.chunks_exact(4).enumerate().any(|(i, b)| {
            i != 1
                && matches!(
                    b,
                    b"isom"
                        | b"iso2"
                        | b"iso3"
                        | b"iso4"
                        | b"iso5"
                        | b"iso6"
                        | b"mp41"
                        | b"mp42"
                        | b"M4V "
                        | b"avc1"
                        | b"av01"
                        | b"dash"
                )
        })
    {
        return None;
    }
    let mut video = false;
    let mut samples = false;
    while !data.is_empty() {
        let (id, body) = mp4_box(&mut data)?;
        match id {
            b"moov" => {
                video |= contains(body, mp4_box, b"trak", |track| {
                    contains(track, mp4_box, b"mdia", |media| {
                        contains(media, mp4_box, b"hdlr", |handler| {
                            handler.len() >= 24 && &handler[8..12] == b"vide"
                        })
                    })
                })
            }
            b"mdat" => samples |= !body.is_empty(),
            _ => {}
        }
    }
    (video && samples).then_some(())
}

fn ebml<'a>(data: &mut &'a [u8]) -> Option<Record<'a>> {
    let id_len = data.first()?.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id = data.get(..id_len)?;
    let width = data.get(id_len)?.leading_zeros() as usize + 1;
    if width > 8 {
        return None;
    }
    let size = data
        .get(id_len..id_len + width)?
        .iter()
        .fold(0u64, |n, byte| (n << 8) | u64::from(*byte));
    let mask = (1u64 << (7 * width)) - 1;
    let rest = &data[id_len + width..];
    // Streaming writers may leave a segment or its last cluster open.
    let len = if size & mask == mask && matches!(id, b"\x18\x53\x80\x67" | b"\x1f\x43\xb6\x75") {
        rest.len()
    } else {
        usize::try_from(size & mask).ok()?
    };
    let payload = rest.get(..len)?;
    *data = &rest[len..];
    Some((id, payload))
}

fn webm(mut data: &[u8]) -> Option<()> {
    let (id, header) = ebml(&mut data)?;
    if id != b"\x1a\x45\xdf\xa3" || !contains(header, ebml, b"\x42\x82", |kind| kind == b"webm") {
        return None;
    }
    let (id, mut segment) = ebml(&mut data)?;
    if id != b"\x18\x53\x80\x67" {
        return None;
    }
    let mut video = false;
    let mut samples = false;
    while !segment.is_empty() {
        let (id, body) = ebml(&mut segment)?;
        match id {
            // Tracks / TrackEntry / TrackType, CodecID
            b"\x16\x54\xae\x6b" => {
                video |= contains(body, ebml, b"\xae", |track| {
                    contains(track, ebml, b"\x83", |kind| kind == [1])
                        && contains(track, ebml, b"\x86", |codec| {
                            matches!(codec, b"V_VP8" | b"V_VP9" | b"V_AV1")
                        })
                })
            }
            // Cluster / SimpleBlock or BlockGroup / Block
            b"\x1f\x43\xb6\x75" => {
                samples |= contains(body, ebml, b"\xa3", |b| b.len() > 4)
                    || contains(body, ebml, b"\xa0", |group| {
                        contains(group, ebml, b"\xa1", |b| b.len() > 4)
                    })
            }
            _ => {}
        }
    }
    (video && samples).then_some(())
}

fn video_mime(bytes: &[u8]) -> OpenBitFunResult<&'static str> {
    if mp4(bytes).is_some() {
        Ok("video/mp4")
    } else if webm(bytes).is_some() {
        Ok("video/webm")
    } else {
        Err(OpenBitFunError::validation(INVALID_VIDEO))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_service;
    use super::*;
    use openbitfun_config_contracts::AppearanceConfig;

    fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = ((payload.len() + 8) as u32).to_be_bytes();
        [size.as_slice(), kind, payload].concat()
    }

    // Structural fixtures exercise container framing. They are not codec tests.
    fn movie(handler: &[u8; 4]) -> Vec<u8> {
        let mut header = [0; 24];
        header[8..12].copy_from_slice(handler);
        let track = boxed(b"trak", &boxed(b"mdia", &boxed(b"hdlr", &header)));
        [
            boxed(b"ftyp", b"mp42\0\0\0\0"),
            boxed(b"moov", &track),
            boxed(b"mdat", &vec![1; CHUNK]),
        ]
        .concat()
    }

    #[test]
    fn containers_must_have_a_video_track_and_sample_data() {
        let mp4 = movie(b"vide");
        let webm = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\x18\x53\x80\x67\xff\x16\x54\xae\x6b\x8c\xae\x8a\x83\x81\x01\x86\x85V_VP9\x1f\x43\xb6\x75\x87\xa3\x85\x81\0\0\x80\x01";
        assert_eq!(video_mime(&mp4).unwrap(), "video/mp4");
        assert_eq!(video_mime(webm).unwrap(), "video/webm");
        assert!(video_mime(&movie(b"soun")).is_err());
        for bytes in [
            &mp4[..mp4.len() - 1],
            &webm[..webm.len() - 1],
            b"movie.mp4 ftyp",
            b"\x1a\x45\xdf\xa3webm",
            b"\0\0\0\x01ftyp\xff\xff\xff\xff\xff\xff\xff\xff",
        ] {
            assert!(video_mime(bytes).is_err());
        }
    }

    async fn call(service: &ConfigService, body: Value) -> OpenBitFunResult<Value> {
        let request: SkinMediaTransferRequest = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(serde_json::to_value(&request).unwrap(), body);
        service.skin_media_transfer(request).await
    }

    async fn upload(service: &ConfigService, bytes: &[u8]) -> OpenBitFunResult<Value> {
        let begin = call(service, json!({"action":"begin","totalBytes":bytes.len()})).await?;
        let id = &begin["uploadId"];
        for (n, part) in bytes.chunks(CHUNK).enumerate() {
            let offset = n * CHUNK;
            let progress = call(service,json!({"action":"append","uploadId":id,"offset":offset,"contentBase64":STANDARD.encode(part)})).await?;
            assert_eq!(progress["offset"], offset + part.len());
        }
        call(service, json!({"action":"finish","uploadId":id})).await
    }

    #[tokio::test]
    async fn upload_is_bounded_host_local_and_can_be_cancelled() {
        let (service, _root) = test_service("skin-media-limits").await;
        let (peer, _peer_root) = test_service("skin-media-other").await;
        assert!(serde_json::from_value::<SkinMediaTransferRequest>(json!({
            "action":"begin","totalBytes":1,"path":"/tmp/file"
        }))
        .is_err());
        for total in [0, MAX_SKIN_VIDEO_BYTES + 1] {
            assert!(service.skin_media.begin(total).await.is_err());
        }
        let one = service.skin_media.begin(2).await.unwrap();
        let id = one["uploadId"].as_str().unwrap();
        assert!(peer.skin_media.append(id, 0, "YQ==").await.is_err());
        for (offset, value) in [(1, "YQ=="), (0, ""), (0, "@@@@"), (0, "AAAA")] {
            assert!(service.skin_media.append(id, offset, value).await.is_err());
        }
        assert!(service
            .skin_media
            .append(id, 0, &"A".repeat(CHUNK * 4 / 3 + 4))
            .await
            .is_err());
        service.skin_media.append(id, 0, "YQ==").await.unwrap();
        assert!(call(&service, json!({"action":"finish","uploadId":id}))
            .await
            .is_err());
        for _ in 0..3 {
            service.skin_media.begin(1).await.unwrap();
        }
        assert!(service.skin_media.begin(1).await.is_err());
        let id = service
            .skin_media
            .uploads
            .lock()
            .await
            .active
            .keys()
            .next()
            .unwrap()
            .clone();
        assert_eq!(
            call(&service, json!({"action":"cancel","uploadId":id}))
                .await
                .unwrap(),
            json!({})
        );
        assert!(service.skin_media.append(&id, 0, "YQ==").await.is_err());
        assert!(upload(&service, b"<svg/>").await.is_err());
        assert!(!service.user_data_dir().await.join("skin-videos").exists());
    }

    #[tokio::test]
    async fn uploaded_images_use_the_same_validated_store() {
        let (service, _root) = test_service("skin-media-image").await;
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        let bytes = cursor.into_inner();
        let result = upload(&service, &bytes).await.unwrap();
        assert_eq!(result["kind"], "image");
        assert_eq!(result["src"], service.save_skin_image(bytes).await.unwrap());
        assert!(service
            .require_skin_video(result["src"].as_str().unwrap())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn selected_pane_video_round_trips_and_every_chunk_is_checked() {
        let (service, _root) = test_service("skin-media-video").await;
        let mut bytes = movie(b"vide");
        let result = upload(&service, &bytes).await.unwrap();
        let src = result["src"].as_str().unwrap();
        assert_eq!(result["kind"], "video");
        assert_eq!(
            src,
            format!("skin-video:{}", hex::encode(Sha256::digest(&bytes)))
        );
        let read = |offset: usize| json!({"action":"read","src":src,"offset":offset});
        assert!(call(&service, read(0)).await.is_err());
        let mut preferences = AppearanceConfig::default();
        preferences
            .save_custom_theme(&json!({
                "name":"Storm","scheme":"dark","background":"#132034","accent":"#fefe55",
                "skin":{"navigation":{"media":{"kind":"video", "src":src}}}
            }))
            .unwrap();
        service
            .set_config("appearance", &preferences)
            .await
            .unwrap();
        service.reload().await.unwrap();
        let (peer, _peer_root) = test_service("skin-media-video-peer").await;
        peer.set_config("appearance", &preferences).await.unwrap();
        let unavailable = call(&peer, read(0)).await.unwrap_err();
        assert!(unavailable
            .to_string()
            .contains(StoredMedia::Video.unavailable()));
        let first = call(&service, read(0)).await.unwrap();
        assert_eq!(first["mime"], "video/mp4");
        assert_eq!(first["nextOffset"], CHUNK);
        assert_eq!(first["contentBase64"], STANDARD.encode(&bytes[..CHUNK]));
        let second = call(&service, read(CHUNK)).await.unwrap();
        assert_eq!(second["nextOffset"], Value::Null);
        assert_eq!(second["contentBase64"], STANDARD.encode(&bytes[CHUNK..]));
        assert!(call(&service, read(CHUNK * 2)).await.is_err());
        assert!(call(&service, read(1)).await.is_err());
        let path = service.require_skin_video(src).await.unwrap();
        bytes[CHUNK] ^= 1;
        fs::write(&path, &bytes).await.unwrap();
        assert!(call(&service, read(CHUNK))
            .await
            .unwrap_err()
            .to_string()
            .contains(INTEGRITY));
        service.skin_media.videos.lock().await.clear();
        assert!(call(&service, read(0))
            .await
            .unwrap_err()
            .to_string()
            .contains(INTEGRITY));
        service
            .set_config("appearance.selection", "system")
            .await
            .unwrap();
        assert!(call(&service, read(CHUNK))
            .await
            .unwrap_err()
            .to_string()
            .contains("current skin"));
        assert!(service
            .require_skin_video("skin-video:../config")
            .await
            .is_err());
    }
}
