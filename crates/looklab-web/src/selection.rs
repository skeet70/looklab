// SPDX-License-Identifier: AGPL-3.0-or-later
//! One catalog selection path for target versions and their qualification scope.

use looklab_model::file::{LookKind, LookVersion};
use looklab_publish::{
    FamilyHeadPage, LookPage, LookSummary, LookVersionPage, SelectionScope, SiteIndex,
    VersionLookShape, VersionSummary, look_shape,
};
use looklab_schema::{EligibilitySnapshotId, TargetEligibilityStatus};

/// The selected target version; no fallback to a maximum or a legacy artifact.
pub fn catalog_version(look: &LookSummary) -> Option<&VersionSummary> {
    let selected = look.selected.as_ref()?;
    look.versions
        .iter()
        .find(|entry| entry.version == selected.version)
}

/// A version a catalog may display for browsing; never a qualified selection.
pub fn browsable_version(look: &LookSummary) -> Option<&VersionSummary> {
    catalog_version(look).or_else(|| {
        look.versions
            .iter()
            .max_by(|left, right| looklab_publish::compare_versions(&left.version, &right.version))
    })
}

pub fn browsable_scope(look: &LookSummary, index: &SiteIndex) -> (SelectionScope, Vec<String>) {
    if look.selected.is_some() {
        catalog_scope(look, index)
    } else {
        (
            SelectionScope::Unassessed,
            vec!["This look has no current version selected.".to_owned()],
        )
    }
}

pub fn catalog_scope(look: &LookSummary, index: &SiteIndex) -> (SelectionScope, Vec<String>) {
    let Some(selected) = look.selected.as_ref() else {
        return (
            SelectionScope::Unassessed,
            vec!["This look has no current version selected.".to_owned()],
        );
    };
    let selected_version = look
        .versions
        .iter()
        .find(|entry| entry.version == selected.version);
    let mut blockers = Vec::new();
    if !selected.applicability.is_current() {
        blockers.push(format!(
            "The selected version is {}.",
            crate::data::applicability_label(&selected.applicability)
        ));
    } else if let Some(version) = selected_version
        && !version.applicability.is_current()
    {
        blockers.push(format!(
            "The selected version is {}.",
            crate::data::applicability_label(&version.applicability)
        ));
    }
    let current = selected.applicability.is_current()
        && selected_version.is_some_and(|version| version.applicability.is_current());
    let permits = selected_version.is_some_and(VersionSummary::permits_new_outputs);
    let evidence = match look.kind {
        LookKind::NativeFamily => native_evidence(
            look.head.as_ref(),
            look.slug.as_str(),
            &selected.version,
            index,
            &mut blockers,
        ),
        LookKind::LutDefined => lut_evidence(
            selected.eligibility.as_ref(),
            selected_version.and_then(|version| version.eligibility_status),
            index,
            &mut blockers,
        ),
    };
    let matchable = selected_version.is_some_and(|entry| entry.matchable);
    let approximated = selected_version.is_some_and(|entry| entry.approximated);
    let early = selected_version
        .is_some_and(|entry| entry.support == looklab_publish::PublishedSupport::EarlyEstimate);
    let scope = if !current || !permits {
        SelectionScope::Unassessed
    } else if (approximated || early) && matchable {
        SelectionScope::Experimental
    } else if evidence == Evidence::Qualified && matchable {
        SelectionScope::Qualified
    } else if evidence == Evidence::SourceLimited && matchable {
        SelectionScope::Experimental
    } else {
        SelectionScope::Unassessed
    };
    (scope, blockers)
}

pub fn catalog_version_scope(
    look: &LookSummary,
    version: &LookVersion,
    index: &SiteIndex,
) -> (SelectionScope, Vec<String>) {
    if look
        .selected
        .as_ref()
        .is_some_and(|selected| selected.version == *version)
    {
        catalog_scope(look, index)
    } else {
        (
            SelectionScope::Unassessed,
            vec![
                "This is an older version. It has not been checked against the current data."
                    .to_owned(),
            ],
        )
    }
}

/// Whether one firmware-card request may read its published card.
///
/// A download produces a new output, so it needs the same current selection,
/// current report and current eligibility as every other new output. A
/// render-tag check only reads a card to compare it with a saved tag, so
/// historical versions stay verifiable.
pub fn card_request_scope(
    look: &LookSummary,
    version: &VersionSummary,
    index: &SiteIndex,
    purpose: crate::data::CardUse,
) -> Result<(), String> {
    if purpose == crate::data::CardUse::VerifyRenderTag {
        return Ok(());
    }
    if !version.card_eligible {
        return Err("This version has no firmware card in its published files.".to_owned());
    }
    let (scope, blockers) = catalog_version_scope(look, &version.version, index);
    if scope == SelectionScope::Unassessed {
        return Err(blockers
            .first()
            .cloned()
            .unwrap_or_else(|| "No firmware card is available for this version.".to_owned()));
    }
    Ok(())
}

pub fn canonical_version(page: &LookPage) -> Option<&LookVersionPage> {
    let selected = page.selected.as_ref()?;
    page.versions
        .iter()
        .find(|entry| entry.version() == &selected.version)
}

pub fn browsable_page_version(page: &LookPage) -> Option<&LookVersionPage> {
    canonical_version(page).or_else(|| {
        page.versions.iter().max_by(|left, right| {
            looklab_publish::compare_versions(left.version(), right.version())
        })
    })
}

/// Browsing and permalink replay never depend on this.
pub fn version_permits_new_outputs(
    page: &LookPage,
    index: &SiteIndex,
    version: &LookVersionPage,
) -> bool {
    if !version.applicability.is_current()
        || version
            .eligibility_status
            .is_some_and(|status| status != TargetEligibilityStatus::Eligible)
    {
        return false;
    }
    match page.kind {
        LookKind::NativeFamily => page.head.as_ref().is_some_and(|head| {
            head.target.family.as_str() == page.slug.as_str()
                && head.version == *version.version()
                && head.applicability.is_current()
                && match head.report.as_ref() {
                    Some(id) => crate::data::report_current(index, id),
                    None => head.source_limited,
                }
        }),
        LookKind::LutDefined => version
            .eligibility
            .as_ref()
            .is_some_and(|id| crate::data::eligibility_current(index, id)),
    }
}

/// The scope and blockers of one published version, including target-only card eligibility.
pub fn version_scope(
    page: &LookPage,
    index: &SiteIndex,
    version: &LookVersionPage,
) -> (SelectionScope, Vec<String>) {
    let mut blockers = Vec::new();
    if !version.applicability.is_current() {
        blockers.push(format!(
            "This version is {}.",
            crate::data::applicability_label(&version.applicability)
        ));
    }
    if matches!(
        look_shape(&version.manifest),
        Ok(VersionLookShape::SourcePreview)
    ) {
        blockers.push(
            "Preview only: no settings to match, no editing-app export and no card.".to_owned(),
        );
    }
    let selected_summary = page
        .selected
        .as_ref()
        .filter(|selected| selected.version == *version.version());
    let selected = selected_summary.is_some();
    if !selected {
        blockers.push("This is not the current version of this look.".to_owned());
    } else if let Some(summary) = selected_summary
        && !summary.applicability.is_current()
    {
        blockers.push(format!(
            "This version is {}.",
            crate::data::applicability_label(&summary.applicability)
        ));
    }
    let evidence = if !selected {
        Evidence::Missing
    } else {
        match page.kind {
            LookKind::NativeFamily => native_evidence(
                page.head.as_ref(),
                page.slug.as_str(),
                version.version(),
                index,
                &mut blockers,
            ),
            LookKind::LutDefined => lut_evidence(
                version.eligibility.as_ref(),
                version.eligibility_status,
                index,
                &mut blockers,
            ),
        }
    };
    let permits = version_permits_new_outputs(page, index, version);
    let current = version.applicability.is_current()
        && selected_summary.is_some_and(|summary| summary.applicability.is_current());
    let scope = if !selected || !current || !permits {
        SelectionScope::Unassessed
    } else if (version.approximated
        || version.support == looklab_publish::PublishedSupport::EarlyEstimate)
        && version.matchable
    {
        SelectionScope::Experimental
    } else if evidence == Evidence::Qualified && version.matchable {
        SelectionScope::Qualified
    } else if evidence == Evidence::SourceLimited && version.matchable {
        SelectionScope::Experimental
    } else {
        SelectionScope::Unassessed
    };
    (scope, blockers)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Evidence {
    /// A current report or eligible target proof backs the version.
    Qualified,
    /// The native family head is explicitly source-limited with no report.
    SourceLimited,
    /// The applicable evidence existed but no longer applies.
    Withdrawn,
    /// No applicable evidence was published for this version.
    Missing,
}

fn native_evidence(
    head: Option<&FamilyHeadPage>,
    family: &str,
    version: &LookVersion,
    index: &SiteIndex,
    blockers: &mut Vec<String>,
) -> Evidence {
    let Some(head) = head else {
        blockers.push("This look has no canonical target for the selected version.".to_owned());
        return Evidence::Missing;
    };
    if head.target.family.as_str() != family {
        blockers.push("This look's canonical target belongs to a different look.".to_owned());
        return Evidence::Missing;
    }
    if head.version != *version {
        blockers.push("This look has no canonical target for the selected version.".to_owned());
        return Evidence::Missing;
    }
    if !head.applicability.is_current() {
        blockers.push(format!(
            "The target's assessment is {}.",
            crate::data::applicability_label(&head.applicability)
        ));
        return Evidence::Withdrawn;
    }
    match head.report.as_ref() {
        Some(id) if crate::data::report_current(index, id) => Evidence::Qualified,
        Some(_) => {
            blockers.push("The target's assessment is no longer current.".to_owned());
            Evidence::Withdrawn
        }
        None if head.source_limited => {
            blockers
                .push("The selected version has not been checked for these settings.".to_owned());
            Evidence::SourceLimited
        }
        None => {
            blockers
                .push("The selected version has not been checked for these settings.".to_owned());
            Evidence::Missing
        }
    }
}

fn lut_evidence(
    id: Option<&EligibilitySnapshotId>,
    status: Option<TargetEligibilityStatus>,
    index: &SiteIndex,
    blockers: &mut Vec<String>,
) -> Evidence {
    let Some(id) = id else {
        blockers.push("The selected version has not been checked for these settings.".to_owned());
        return Evidence::Missing;
    };
    match index.eligibility.iter().find(|entry| &entry.id == id) {
        Some(entry)
            if entry.status == TargetEligibilityStatus::Eligible
                && status.is_none_or(|status| status == TargetEligibilityStatus::Eligible) =>
        {
            Evidence::Qualified
        }
        Some(_) => {
            blockers.push("This version cannot be used for new matches or downloads.".to_owned());
            Evidence::Withdrawn
        }
        None => {
            blockers.push(
                "This version cannot be used for new matches yet: its eligibility record is missing."
                    .to_owned(),
            );
            Evidence::Missing
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_model::file::{LookKind, LookVersion, Slug, WbPolicy};
    use looklab_publish::{
        ArtifactEntry, ArtifactHash, ArtifactName, EligibilityEntry, FamilyHeadPage, GateSummary,
        LookListing, LookStatus, LookSummary, LookVisibility, ProvenanceSummary,
        ReportSummaryEntry, SelectedTargetSummary, SitePath, VersionManifest, VersionNotes,
        VersionSummary,
    };
    use looklab_schema::{
        Applicability, AssessmentOutcome, FamilyTargetId, LookId, ModelSubject, ModelVersionId,
        PublishedTargetId, QualificationCapability, SafetyCheck, TargetBasis, TargetVersion,
    };

    fn target() -> FamilyTargetId {
        FamilyTargetId {
            family: LookId::new("provia").expect("family"),
            version: TargetVersion::new(1).expect("target version"),
        }
    }

    fn version_summary() -> VersionSummary {
        VersionSummary {
            support: looklab_publish::PublishedSupport::Unstated,
            version: LookVersion::new("1.0.0").expect("version"),
            status: LookStatus::Published,
            matchable: true,
            card_eligible: false,
            approximated: false,
            applicability: Applicability::Current,
            eligibility_status: None,
            wanted_colours: Default::default(),
            card: None,
            manifest: SitePath::new("data/looks/provia/1.0.0/manifest.json").expect("path"),
            manifest_sha256: ArtifactHash::of(b""),
            manifest_bytes: 0,
            artifact: ArtifactName::new("look.looklab").expect("artifact"),
            sha256: ArtifactHash::of(b""),
            bytes: 0,
        }
    }

    fn summary(report: Option<looklab_schema::ModelReportId>) -> LookSummary {
        LookSummary {
            slug: Slug::new("provia").expect("slug"),
            name: "Provia".to_owned(),
            kind: LookKind::NativeFamily,
            wb_policy: WbPolicy::Adaptive,
            visibility: LookVisibility::Public,
            head: Some(FamilyHeadPage {
                target: target(),
                version: LookVersion::new("1.0.0").expect("version"),
                source_limited: report.is_none(),
                safety: looklab_schema::CandidateSafety {
                    numerical: SafetyCheck::Passed,
                    release_gates: SafetyCheck::Passed,
                },
                report,
                applicability: Applicability::Current,
            }),
            selected: Some(SelectedTargetSummary {
                version: LookVersion::new("1.0.0").expect("version"),
                eligibility: None,
                applicability: Applicability::Current,
            }),
            versions: vec![version_summary()],
        }
    }

    fn report_entry(
        id: &looklab_schema::ModelReportId,
        applicability: Applicability,
    ) -> ReportSummaryEntry {
        ReportSummaryEntry {
            report: *id,
            subject: ModelSubject::SharedFamily {
                family: target().family,
            },
            candidate: ModelVersionId::SharedFamily { target: target() },
            capability: QualificationCapability::NativePrediction,
            outcome: AssessmentOutcome::Pass,
            applicability,
            path: SitePath::new(format!("data/reports/{id}.json")).expect("path"),
            sha256: ArtifactHash::of(b""),
            bytes: 0,
        }
    }

    fn eligibility_entry(status: TargetEligibilityStatus) -> EligibilityEntry {
        EligibilityEntry {
            id: EligibilitySnapshotId::from_digest([7; 32]),
            target: PublishedTargetId::from(&target()),
            basis: TargetBasis::LutComposition,
            status,
            path: SitePath::new("data/eligibility/7.json").expect("path"),
            sha256: ArtifactHash::of(b""),
            bytes: 0,
        }
    }

    fn index(look: LookSummary) -> SiteIndex {
        SiteIndex {
            format: looklab_publish::SITE_FORMAT.to_owned(),
            community_snapshot_version: 0,
            bodies: Vec::new(),
            manuals: Vec::new(),
            interfaces: Vec::new(),
            input_transforms: Vec::new(),
            looks: vec![look],
            scenes: Vec::new(),
            reports: Vec::new(),
            eligibility: Vec::new(),
            current: Vec::new(),
            bundles: Vec::new(),
            reference_preview: None,
        }
    }

    fn lut_summary(
        eligibility: Option<EligibilitySnapshotId>,
        status: Option<TargetEligibilityStatus>,
    ) -> LookSummary {
        let mut version = version_summary();
        version.eligibility_status = status;
        LookSummary {
            slug: Slug::new("custom").expect("slug"),
            name: "Custom".to_owned(),
            kind: LookKind::LutDefined,
            wb_policy: WbPolicy::Adaptive,
            visibility: LookVisibility::Public,
            head: None,
            selected: Some(SelectedTargetSummary {
                version: LookVersion::new("1.0.0").expect("version"),
                eligibility,
                applicability: Applicability::Current,
            }),
            versions: vec![version],
        }
    }

    #[test]
    fn a_source_limited_selected_target_is_experimental() {
        let look = summary(None);
        let index = index(look.clone());
        let (scope, blockers) = catalog_scope(&look, &index);
        assert_eq!(scope, SelectionScope::Experimental);
        assert_eq!(
            blockers.len(),
            1,
            "the missing assessment is the only blocker"
        );
        assert_eq!(
            browsable_scope(&look, &index).0,
            SelectionScope::Experimental
        );
        assert_eq!(
            crate::data::selection_scope_label(scope),
            crate::data::selection_scope_label(SelectionScope::Experimental)
        );
        assert_ne!(
            crate::data::selection_scope_label(scope),
            crate::data::selection_scope_label(SelectionScope::Qualified)
        );
    }

    #[test]
    fn a_current_report_makes_the_selected_target_qualified() {
        let report = looklab_schema::ModelReportId::from_digest([3; 32]);
        let look = summary(Some(report));
        let mut index = index(look.clone());
        index
            .reports
            .push(report_entry(&report, Applicability::Current));
        let (scope, blockers) = catalog_scope(&look, &index);
        assert_eq!(scope, SelectionScope::Qualified);
        assert!(blockers.is_empty(), "{blockers:?}");
    }

    #[test]
    fn a_report_id_alone_does_not_qualify_the_target() {
        let report = looklab_schema::ModelReportId::from_digest([3; 32]);
        let look = summary(Some(report));
        let index = index(look.clone());
        let (scope, blockers) = catalog_scope(&look, &index);
        assert_eq!(scope, SelectionScope::Unassessed);
        assert!(
            blockers
                .iter()
                .any(|blocker| blocker.contains("no longer current")),
            "{blockers:?}"
        );
    }

    #[test]
    fn an_invalidated_report_withdraws_the_qualified_label() {
        let report = looklab_schema::ModelReportId::from_digest([3; 32]);
        let look = summary(Some(report));
        let mut index = index(look.clone());
        index.reports.push(report_entry(
            &report,
            Applicability::Invalidated {
                reason: looklab_schema::InvalidationReason::Withdrawal,
            },
        ));
        let (scope, blockers) = catalog_scope(&look, &index);
        assert_eq!(scope, SelectionScope::Unassessed);
        assert!(
            blockers
                .iter()
                .any(|blocker| blocker.contains("no longer current")),
            "{blockers:?}"
        );
    }

    #[test]
    fn a_lut_target_with_a_current_eligible_snapshot_is_qualified() {
        let id = EligibilitySnapshotId::from_digest([7; 32]);
        let look = lut_summary(Some(id), Some(TargetEligibilityStatus::Eligible));
        let mut index = index(look.clone());
        index
            .eligibility
            .push(eligibility_entry(TargetEligibilityStatus::Eligible));
        let (scope, blockers) = catalog_scope(&look, &index);
        assert_eq!(scope, SelectionScope::Qualified);
        assert!(blockers.is_empty(), "{blockers:?}");
    }

    #[test]
    fn an_ineligible_lut_target_does_not_grant_new_outputs() {
        let id = EligibilitySnapshotId::from_digest([7; 32]);
        let look = lut_summary(Some(id), Some(TargetEligibilityStatus::Ineligible));
        let mut index = index(look.clone());
        index
            .eligibility
            .push(eligibility_entry(TargetEligibilityStatus::Ineligible));
        let (scope, blockers) = catalog_scope(&look, &index);
        assert_eq!(scope, SelectionScope::Unassessed);
        assert!(
            blockers
                .iter()
                .any(|blocker| blocker.contains("cannot be used")),
            "{blockers:?}"
        );
    }

    #[test]
    fn a_lut_target_without_its_eligibility_record_is_unassessed() {
        let id = EligibilitySnapshotId::from_digest([7; 32]);
        let look = lut_summary(Some(id), None);
        let index = index(look.clone());
        let (scope, blockers) = catalog_scope(&look, &index);
        assert_eq!(scope, SelectionScope::Unassessed);
        assert!(
            blockers
                .iter()
                .any(|blocker| blocker.contains("eligibility record is missing")),
            "{blockers:?}"
        );
    }

    #[test]
    fn an_older_version_never_permits_new_outputs() {
        let look = summary(None);
        let index = index(look.clone());
        let (scope, blockers) =
            catalog_version_scope(&look, &LookVersion::new("0.9.0").expect("version"), &index);
        assert_eq!(scope, SelectionScope::Unassessed);
        assert!(
            blockers
                .iter()
                .any(|blocker| blocker.contains("older version")),
            "{blockers:?}"
        );
    }

    #[test]
    fn a_current_experimental_target_downloads_its_card_without_a_camera() {
        let mut look = summary(None);
        let mut version = version_summary();
        version.card_eligible = true;
        version.support = looklab_publish::PublishedSupport::EarlyEstimate;
        look.versions = vec![version.clone()];
        let index = index(look.clone());
        assert!(index.bodies.is_empty(), "the card is not tied to a camera");
        assert_eq!(
            card_request_scope(&look, &version, &index, crate::data::CardUse::Download),
            Ok(())
        );
        assert_eq!(
            catalog_version_scope(&look, &version.version, &index).0,
            SelectionScope::Experimental
        );
    }

    #[test]
    fn a_historical_version_never_downloads_a_new_card() {
        let look = summary(None);
        let index = index(look.clone());
        let mut historical = version_summary();
        historical.version = LookVersion::new("0.9.0").expect("version");
        historical.card_eligible = true;
        let error = card_request_scope(&look, &historical, &index, crate::data::CardUse::Download)
            .expect_err("a historical version must not hand out a new card");
        assert!(error.contains("older version"), "{error}");
    }

    #[test]
    fn an_ineligible_lut_version_never_downloads_a_new_card() {
        let id = EligibilitySnapshotId::from_digest([7; 32]);
        let mut look = lut_summary(Some(id), Some(TargetEligibilityStatus::Ineligible));
        look.versions[0].card_eligible = true;
        let mut index = index(look.clone());
        index
            .eligibility
            .push(eligibility_entry(TargetEligibilityStatus::Ineligible));
        let version = &look.versions[0];
        let error = card_request_scope(&look, version, &index, crate::data::CardUse::Download)
            .expect_err("an ineligible version must not hand out a new card");
        assert!(error.contains("cannot be used"), "{error}");
    }

    #[test]
    fn an_invalidated_version_never_downloads_a_new_card() {
        let mut look = summary(None);
        look.versions[0].card_eligible = true;
        look.selected.as_mut().expect("selected").applicability = Applicability::Invalidated {
            reason: looklab_schema::InvalidationReason::Withdrawal,
        };
        let index = index(look.clone());
        let error = card_request_scope(
            &look,
            &look.versions[0],
            &index,
            crate::data::CardUse::Download,
        )
        .expect_err("an invalidated version must not hand out a new card");
        assert!(error.contains("no longer valid"), "{error}");
    }

    #[test]
    fn a_withdrawn_report_never_downloads_a_new_card() {
        let report = looklab_schema::ModelReportId::from_digest([3; 32]);
        let mut look = summary(Some(report));
        look.versions[0].card_eligible = true;
        let mut index = index(look.clone());
        index.reports.push(report_entry(
            &report,
            Applicability::Invalidated {
                reason: looklab_schema::InvalidationReason::Withdrawal,
            },
        ));
        let error = card_request_scope(
            &look,
            &look.versions[0],
            &index,
            crate::data::CardUse::Download,
        )
        .expect_err("a withdrawn report must not hand out a new card");
        assert!(error.contains("no longer current"), "{error}");
    }

    #[test]
    fn a_version_without_a_published_card_never_downloads_one() {
        let look = summary(None);
        let index = index(look.clone());
        let error = card_request_scope(
            &look,
            &look.versions[0],
            &index,
            crate::data::CardUse::Download,
        )
        .expect_err("a version with no card artifact must refuse the download");
        assert!(error.contains("no firmware card"), "{error}");
    }

    #[test]
    fn a_render_tag_check_still_reads_a_historical_card() {
        let look = summary(None);
        let index = index(look.clone());
        let mut historical = version_summary();
        historical.version = LookVersion::new("0.9.0").expect("version");
        assert_eq!(
            card_request_scope(
                &look,
                &historical,
                &index,
                crate::data::CardUse::VerifyRenderTag,
            ),
            Ok(())
        );
        assert!(
            card_request_scope(&look, &historical, &index, crate::data::CardUse::Download).is_err(),
            "the same historical version is not a new download"
        );
    }

    fn manifest(version: &str, artifacts: &[&str]) -> VersionManifest {
        VersionManifest {
            look: Slug::new("provia").expect("slug"),
            version: LookVersion::new(version).expect("version"),
            artifacts: artifacts
                .iter()
                .map(|name| ArtifactEntry {
                    name: ArtifactName::new(*name).expect("artifact"),
                    sha256: ArtifactHash::of(b""),
                    bytes: 0,
                })
                .collect(),
            status: LookStatus::Published,
            gate_summary: GateSummary::default(),
            provenance: ProvenanceSummary::default(),
        }
    }

    fn page_version(
        version: &str,
        support: looklab_publish::PublishedSupport,
        card_eligible: bool,
    ) -> LookVersionPage {
        LookVersionPage {
            manifest: manifest(version, &["look.looklab", "preview.lut33", "card.llk"]),
            blobs: Vec::new(),
            notes: VersionNotes::default(),
            matchable: true,
            card_eligible,
            approximated: false,
            support,
            canonical: true,
            eligibility: None,
            eligibility_status: None,
            applicability: Applicability::Current,
        }
    }

    fn page(head: FamilyHeadPage, versions: Vec<LookVersionPage>) -> LookPage {
        LookPage {
            slug: Slug::new("provia").expect("slug"),
            name: "Provia".to_owned(),
            kind: LookKind::NativeFamily,
            wb_policy: WbPolicy::Adaptive,
            description: String::new(),
            aliases: Vec::new(),
            license: None,
            listing: LookListing::default(),
            superseded_by: None,
            head: Some(head),
            selected: Some(SelectedTargetSummary {
                version: LookVersion::new("1.0.0").expect("version"),
                eligibility: None,
                applicability: Applicability::Current,
            }),
            versions,
        }
    }

    fn head(report: Option<looklab_schema::ModelReportId>) -> FamilyHeadPage {
        FamilyHeadPage {
            target: target(),
            version: LookVersion::new("1.0.0").expect("version"),
            source_limited: report.is_none(),
            safety: looklab_schema::CandidateSafety {
                numerical: SafetyCheck::Passed,
                release_gates: SafetyCheck::Passed,
            },
            report,
            applicability: Applicability::Current,
        }
    }

    #[test]
    fn an_invalidated_report_blocks_the_page_outputs() {
        let report = looklab_schema::ModelReportId::from_digest([3; 32]);
        let page = page(
            head(Some(report)),
            vec![page_version(
                "1.0.0",
                looklab_publish::PublishedSupport::Checked,
                true,
            )],
        );
        let mut index = index(summary(None));
        index.reports.push(report_entry(
            &report,
            Applicability::Invalidated {
                reason: looklab_schema::InvalidationReason::Withdrawal,
            },
        ));
        let version = &page.versions[0];
        let (scope, blockers) = version_scope(&page, &index, version);
        assert_eq!(scope, SelectionScope::Unassessed);
        assert!(!version_permits_new_outputs(&page, &index, version));
        assert!(
            blockers
                .iter()
                .any(|blocker| blocker.contains("no longer current")),
            "{blockers:?}"
        );
    }

    #[test]
    fn a_source_limited_early_estimate_keeps_its_card_and_match() {
        let page = page(
            head(None),
            vec![page_version(
                "1.0.0",
                looklab_publish::PublishedSupport::EarlyEstimate,
                true,
            )],
        );
        let index = index(summary(None));
        let version = &page.versions[0];
        let (scope, _) = version_scope(&page, &index, version);
        assert_eq!(scope, SelectionScope::Experimental);
        assert!(version_permits_new_outputs(&page, &index, version));
    }

    #[test]
    fn a_historical_page_version_is_browsable_but_not_a_new_output() {
        let page = page(
            head(None),
            vec![page_version(
                "0.9.0",
                looklab_publish::PublishedSupport::Checked,
                true,
            )],
        );
        let index = index(summary(None));
        let version = &page.versions[0];
        let (scope, blockers) = version_scope(&page, &index, version);
        assert_eq!(scope, SelectionScope::Unassessed);
        assert!(!version_permits_new_outputs(&page, &index, version));
        assert!(
            blockers
                .iter()
                .any(|blocker| blocker.contains("not the current version")),
            "{blockers:?}"
        );
    }

    #[test]
    fn a_lut_without_proof_does_not_permit_page_outputs() {
        let mut page = page(
            head(None),
            vec![page_version(
                "1.0.0",
                looklab_publish::PublishedSupport::Checked,
                true,
            )],
        );
        page.kind = LookKind::LutDefined;
        page.head = None;
        page.versions[0].eligibility = None;
        let index = index(summary(None));
        let version = &page.versions[0];
        let (scope, _) = version_scope(&page, &index, version);
        assert_eq!(scope, SelectionScope::Unassessed);
        assert!(!version_permits_new_outputs(&page, &index, version));
    }
}
