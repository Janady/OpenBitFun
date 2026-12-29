//! A skin outlives its source conversation. Keep only the content address in
//! settings, and serve the selected image from the executing host on demand.

use super::ConfigService;
use crate::service::config::MAX_SKIN_IMAGE_BYTES;
use crate::util::errors::{OpenBitFunError, OpenBitFunResult};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use image::{ImageFormat, ImageReader};
use openbitfun_config_contracts::custom_theme::skin_image_digest;
use openbitfun_services_core::json_store::JsonFileStore;
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::path::PathBuf;
use tokio::fs;
use tokio::io::AsyncReadExt;
use tokio::task::spawn_blocking;

const MAX_EDGE: u32 = 8192;
const MAX_PIXELS: u64 = 12_000_000;
const UNAVAILABLE: &str = "The selected skin image is unavailable on this device";

fn image_format(bytes: &[u8]) -> OpenBitFunResult<ImageFormat> {
    match image::guess_format(bytes) {
        Ok(format @ (ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP)) => Ok(format),
        _ => Err(OpenBitFunError::validation(
            "Use a PNG, JPEG or WebP skin image",
        )),
    }
}

fn validate_image(bytes: &[u8], decode: bool) -> OpenBitFunResult<ImageFormat> {
    let format = image_format(bytes)?;
    let reader = || {
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_EDGE);
        limits.max_image_height = Some(MAX_EDGE);
        limits.max_alloc = Some(96 * 1024 * 1024);
        reader.limits(limits);
        reader
    };
    let (width, height) = reader().into_dimensions().map_err(|_| {
        OpenBitFunError::validation("Invalid skin image header or dimensions over 8192 pixels")
    })?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(OpenBitFunError::validation(
            "Skin images must be at most 12 megapixels",
        ));
    }
    // A valid header alone does not mean the source can be decoded. Check once
    // before publishing, then preserve the original bytes and attachment hash.
    if decode {
        reader()
            .decode()
            .map_err(|_| OpenBitFunError::validation("Invalid skin image data"))?;
    }
    Ok(format)
}

impl ConfigService {
    async fn skin_image_dir(&self, create: bool) -> OpenBitFunResult<PathBuf> {
        let dir = self.user_data_dir().await.join("skin-images");
        if create {
            fs::create_dir_all(&dir)
                .await
                .map_err(|_| OpenBitFunError::io("Unable to create skin image storage"))?;
        }
        if !fs::symlink_metadata(&dir)
            .await
            .is_ok_and(|meta| meta.is_dir())
        {
            return Err(OpenBitFunError::io(UNAVAILABLE));
        }
        Ok(dir)
    }

    pub(crate) async fn save_skin_image(&self, bytes: Vec<u8>) -> OpenBitFunResult<String> {
        if bytes.len() > MAX_SKIN_IMAGE_BYTES {
            return Err(OpenBitFunError::validation(
                "Skin images must be at most 4 MiB",
            ));
        }
        let (digest, bytes) = spawn_blocking(move || {
            validate_image(&bytes, true)?;
            Ok::<_, OpenBitFunError>((hex::encode(Sha256::digest(&bytes)), bytes))
        })
        .await
        .map_err(|_| OpenBitFunError::io("Unable to validate skin image"))??;
        let path = self.skin_image_dir(true).await?.join(&digest);
        JsonFileStore
            .write_bytes_atomic_strict(&path, bytes)
            .await
            .map_err(|_| OpenBitFunError::io("Unable to save skin image"))?;
        Ok(format!("skin-image:{digest}"))
    }

    async fn check_selected_image(&self, src: &str) -> OpenBitFunResult<()> {
        let manager = self.manager.read().await;
        let preferences = &manager.get_config().appearance;
        let selected = preferences
            .custom_themes()
            .find(|theme| theme.id == preferences.selection)
            .and_then(|theme| theme.skin);
        if !selected.is_some_and(|skin| skin.uses_image(src)) {
            return Err(OpenBitFunError::validation(
                "Only the current skin image can be read",
            ));
        }
        Ok(())
    }

    pub(crate) async fn require_skin_image(&self, src: &str) -> OpenBitFunResult<PathBuf> {
        let digest = skin_image_digest(src)
            .ok_or_else(|| OpenBitFunError::validation("Invalid skin image ID"))?;
        let path = self.skin_image_dir(false).await?.join(digest);
        let meta = fs::symlink_metadata(&path)
            .await
            .map_err(|_| OpenBitFunError::io(UNAVAILABLE))?;
        if !meta.is_file() || meta.len() > MAX_SKIN_IMAGE_BYTES as u64 {
            return Err(OpenBitFunError::io(UNAVAILABLE));
        }
        Ok(path)
    }

    pub(super) async fn selected_skin_image(&self, digest: &str) -> OpenBitFunResult<String> {
        let src = format!("skin-image:{digest}");
        self.check_selected_image(&src).await?;
        let path = self.require_skin_image(&src).await?;
        let mut bytes = Vec::new();
        fs::File::open(&path)
            .await
            .map_err(|_| OpenBitFunError::io(UNAVAILABLE))?
            .take(MAX_SKIN_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| OpenBitFunError::io(UNAVAILABLE))?;
        let expected = digest.to_owned();
        let data = spawn_blocking(move || {
            if bytes.len() > MAX_SKIN_IMAGE_BYTES || hex::encode(Sha256::digest(&bytes)) != expected
            {
                return Err(OpenBitFunError::io(
                    "Saved skin image failed its integrity check",
                ));
            }
            let mut data = format!(
                "data:{};base64,",
                validate_image(&bytes, false)?.to_mime_type()
            );
            STANDARD.encode_string(bytes, &mut data);
            Ok(data)
        })
        .await
        .map_err(|_| OpenBitFunError::io(UNAVAILABLE))??;
        // Never hold the config lock across IO. The selection can change while
        // this request is reading and encoding its image.
        self.check_selected_image(&src).await?;
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_service;
    use super::*;
    use openbitfun_config_contracts::AppearanceConfig;
    use serde_json::json;

    fn png(width: u32) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(width, 8)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    #[tokio::test]
    async fn selected_skin_image_is_private_read_only_and_checked_on_every_read() {
        let (service, _root) = test_service("skin-images").await;
        let bytes = png(16);
        let src = service.save_skin_image(bytes.clone()).await.unwrap();
        assert_eq!(src, service.save_skin_image(bytes.clone()).await.unwrap());
        let digest = skin_image_digest(&src).unwrap();
        let path = format!("appearance.skin_image.{digest}");
        assert!(service.get_config::<String>(Some(&path)).await.is_err());
        let mut preferences = AppearanceConfig::default();
        preferences
            .save_custom_theme(&json!({
                "name":"Storm", "scheme":"dark", "background":"#112233", "accent":"#eeff44",
                "skin":{"media":{"kind":"image", "src":src}}
            }))
            .unwrap();
        service
            .set_config("appearance", &preferences)
            .await
            .unwrap();
        service.reload().await.unwrap();
        let data: String = service.get_config(Some(&path)).await.unwrap();
        assert_eq!(
            data,
            format!("data:image/png;base64,{}", STANDARD.encode(&bytes))
        );
        assert!(service.set_config(&path, "replacement").await.is_err());
        assert!(service
            .get_config::<String>(Some("appearance.skin_image../config"))
            .await
            .is_err());
        let (peer, _other_root) = test_service("skin-image-peer").await;
        peer.set_config("appearance", &preferences).await.unwrap();
        assert!(peer
            .get_config::<String>(Some(&path))
            .await
            .unwrap_err()
            .to_string()
            .contains(UNAVAILABLE));
        let stored = service.skin_image_dir(false).await.unwrap().join(digest);
        fs::write(stored, png(24)).await.unwrap();
        assert!(service
            .get_config::<String>(Some(&path))
            .await
            .unwrap_err()
            .to_string()
            .contains("integrity"));
        service.save_skin_image(bytes).await.unwrap();
        service
            .set_config("appearance.selection", "system")
            .await
            .unwrap();
        assert!(service.get_config::<String>(Some(&path)).await.is_err());
    }

    #[tokio::test]
    async fn only_the_current_skins_side_panel_images_are_readable() {
        let (service, _root) = test_service("skin-panes").await;
        let left = service.save_skin_image(png(32)).await.unwrap();
        let right = service.save_skin_image(png(48)).await.unwrap();
        let key = |src: &str| format!("appearance.skin_image.{}", skin_image_digest(src).unwrap());
        let mut preferences = AppearanceConfig::default();
        preferences
            .save_custom_theme(&json!({
                "name":"Side panels", "scheme":"dark", "background":"#151719", "accent":"#f4ef19",
                "skin":{"navigation":{"media":{"kind":"image","src":left}},
                        "auxiliary":{"media":{"kind":"image","src":right}}}
            }))
            .unwrap();
        service
            .set_config("appearance", &preferences)
            .await
            .unwrap();
        service.reload().await.unwrap();
        for (src, width) in [(&left, 32), (&right, 48)] {
            let data: String = service.get_config(Some(&key(src))).await.unwrap();
            assert_eq!(
                data,
                format!("data:image/png;base64,{}", STANDARD.encode(png(width)))
            );
        }
        preferences
            .save_custom_theme(&json!({
                "name":"Desk", "scheme":"dark", "background":"#141617", "accent":"#f4ef19",
                "skin":{"auxiliary":{"media":{"kind":"image","src":left}}}
            }))
            .unwrap();
        service
            .set_config("appearance", &preferences)
            .await
            .unwrap();
        assert!(service
            .get_config::<String>(Some(&key(&left)))
            .await
            .is_ok());
        assert!(service
            .get_config::<String>(Some(&key(&right)))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn invalid_skin_images_are_never_published() {
        let (service, _root) = test_service("invalid-skin-images").await;
        for bytes in [
            b"<svg/>".to_vec(),
            png(MAX_EDGE + 1),
            png(16)[..32].to_vec(),
            vec![0; MAX_SKIN_IMAGE_BYTES + 1],
        ] {
            assert!(service.save_skin_image(bytes).await.is_err());
        }
        assert!(!service.user_data_dir().await.join("skin-images").exists());
    }
}
