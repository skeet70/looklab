// SPDX-License-Identifier: AGPL-3.0-or-later
//! Renderer evidence read from the uploaded sanitized metadata ([docs/07 §2]).
//!
//! The sanitizer keeps the JPEG's EXIF `Software` tag and the whitelisted
//! Fujifilm look fields, and drops the raw maker-note block. For a make whose
//! maker notes yield look fields, a non-empty `look` is the envelope's
//! maker-note evidence; the paired RAW's maker notes are not uploaded.

use looklab_meta::{EditorApp, Renderer, RendererEvidence, classify_renderer};
use looklab_upload::ManifestMetadata;

/// What intake does with one uploaded image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// A camera render, including an in-camera conversion or X RAW STUDIO.
    Camera,
    /// An external editor saved the JPEG, so its colours show that edit.
    Editor { app: EditorApp },
    /// The JPEG carries no camera settings the sanitizer recognized.
    Resaved,
}

impl Disposition {
    /// Client claims are not an input: only the whitelisted fields decide.
    pub fn of(metadata: &ManifestMetadata) -> Self {
        match classify_renderer(RendererEvidence {
            software: metadata.software.as_deref(),
            makernotes: metadata.look.is_some()
                || !looklab_meta::make_has_look_fields(metadata.make.as_deref()),
            raw_makernotes: false,
            raw_firmware: None,
        }) {
            Renderer::Camera => Self::Camera,
            Renderer::Editor { app } => Self::Editor { app },
            Renderer::Resaved { .. } => Self::Resaved,
        }
    }

    /// Whether intake keeps the image out of every scientific path.
    pub const fn excluded(self) -> bool {
        !matches!(self, Self::Camera)
    }

    /// The contributor-visible reason for an excluded image ([docs/07 §5]).
    pub fn reason(self) -> Option<String> {
        match self {
            Self::Camera => None,
            Self::Editor { app } => Some(format!(
                "Exported from {}. Edited exports measure your edit, not the camera's look. Use the original from the memory card.",
                app.name()
            )),
            Self::Resaved => Some(
                "This JPEG has no camera settings. Use the original from the memory card."
                    .to_owned(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_upload::LookSettings;

    fn metadata(make: Option<&str>, software: Option<&str>, look: bool) -> ManifestMetadata {
        ManifestMetadata {
            make: make.map(str::to_owned),
            model: Some("X-T5".to_owned()),
            firmware: Some("2.10".to_owned()),
            lens_model: None,
            focal_length_mm: None,
            iso: None,
            shutter_seconds: None,
            aperture_f_number: None,
            exposure_compensation_ev: None,
            as_shot_wb: None,
            capture_month: None,
            software: software.map(str::to_owned),
            render_tag: None,
            render_tag_malformed: false,
            look: look.then(LookSettings::default),
        }
    }

    #[test]
    fn editor_software_wins_over_maker_notes() {
        let metadata = metadata(
            Some("Fujifilm"),
            Some("Adobe Photoshop Lightroom Classic 13.2 (Windows)"),
            true,
        );
        let disposition = Disposition::of(&metadata);
        assert_eq!(
            disposition,
            Disposition::Editor {
                app: EditorApp::Lightroom
            }
        );
        assert!(disposition.excluded());
        assert!(
            disposition
                .reason()
                .expect("reason")
                .starts_with("Exported from Adobe Lightroom.")
        );
    }

    #[test]
    fn camera_firmware_with_look_evidence_is_a_camera_render() {
        let disposition = Disposition::of(&metadata(
            Some("Fujifilm"),
            Some("Digital Camera X-T5 Ver2.10"),
            true,
        ));
        assert_eq!(disposition, Disposition::Camera);
        assert!(!disposition.excluded());
        assert!(disposition.reason().is_none());
    }

    #[test]
    fn fujifilm_without_look_evidence_is_re_saved() {
        let disposition = Disposition::of(&metadata(Some("Fujifilm"), Some("iOS 17.5.1"), false));
        assert_eq!(disposition, Disposition::Resaved);
        assert!(disposition.excluded());
        assert_eq!(
            disposition.reason().as_deref(),
            Some("This JPEG has no camera settings. Use the original from the memory card.")
        );
    }

    #[test]
    fn another_make_without_look_evidence_is_a_camera_render() {
        for make in ["Hasselblad", "OM System", "Sony", "Nikon"] {
            let disposition = Disposition::of(&metadata(
                Some(make),
                Some("Digital Camera X-T5 Ver2.10"),
                false,
            ));
            assert_eq!(disposition, Disposition::Camera, "{make}");
        }
    }

    #[test]
    fn an_unknown_make_without_look_evidence_is_a_camera_render() {
        let disposition =
            Disposition::of(&metadata(None, Some("Digital Camera X-T5 Ver2.10"), false));
        assert_eq!(disposition, Disposition::Camera);
    }

    #[test]
    fn an_editor_export_without_look_evidence_is_still_an_editor_export() {
        let disposition =
            Disposition::of(&metadata(Some("Fujifilm"), Some("darktable 4.6.1"), false));
        assert_eq!(
            disposition,
            Disposition::Editor {
                app: EditorApp::Darktable
            }
        );
    }

    #[test]
    fn an_editor_export_of_another_make_is_an_editor_export() {
        let disposition = Disposition::of(&metadata(
            Some("Hasselblad"),
            Some("Adobe Photoshop Lightroom Classic 13.2 (Windows)"),
            false,
        ));
        assert_eq!(
            disposition,
            Disposition::Editor {
                app: EditorApp::Lightroom
            }
        );
    }
}
