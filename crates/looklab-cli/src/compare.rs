// SPDX-License-Identifier: AGPL-3.0-or-later
//! `looklab compare`: the probe-set comparison of two Looks.

use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
use looklab_color::Xyz;
use looklab_color::ucs::Ucs;
use looklab_model::probes;
use looklab_model::{LayerValues, LookDocument, LookInput, Probe, ProbeSet, Target};
use looklab_report::{
    ComparisonInput, Covariance3, FunctionName, LookFunction, ReportSource, Support, compare,
    comparison_page,
};

use crate::util;

#[derive(Debug, Args)]
pub struct CompareArgs {
    /// First `.looklab` file.
    pub a: PathBuf,
    /// Second `.looklab` file.
    pub b: PathBuf,
    #[arg(long)]
    pub out: PathBuf,
    /// Also write `comparison.json` beside the HTML file.
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: &CompareArgs) -> Result<()> {
    let a = util::load_document(&args.a)?;
    let b = util::load_document(&args.b)?;
    let probes = probes::v1();

    let a_function = DocumentFunction::new(&a, &probes)?;
    let b_function = DocumentFunction::new(&b, &probes)?;
    let comparison = compare(&ComparisonInput {
        a: &a_function,
        b: &b_function,
        probes: &probes,
        a_name: a_function.name(),
        b_name: b_function.name(),
    });

    let page = comparison_page(
        &comparison,
        &ReportSource::from_document(&a),
        &ReportSource::from_document(&b),
    );
    let written = crate::write(&args.out, page.as_bytes())?;
    if args.json {
        let json_path = util::replace_extension(&args.out, "", "json");
        let json = serde_json::to_string_pretty(&comparison)?;
        crate::write(&json_path, json.as_bytes())?;
        eprintln!("comparison JSON: {}", json_path.display());
    }
    eprintln!(
        "comparison HTML: {} ({} bytes)",
        args.out.display(),
        written
    );
    println!("{}", comparison.summary);
    Ok(())
}

pub(crate) struct DocumentFunction<'a> {
    document: &'a LookDocument,
    target: Target<'a>,
    probes: &'a ProbeSet,
    name: FunctionName,
}

impl<'a> DocumentFunction<'a> {
    pub(crate) fn new(document: &'a LookDocument, probes: &'a ProbeSet) -> Result<Self> {
        let identity = &document.file.look;
        Ok(Self {
            document,
            target: document.target()?,
            probes,
            name: FunctionName::new(format!(
                "{} {}",
                identity.slug.as_str(),
                identity.version.as_str()
            )),
        })
    }

    fn name(&self) -> &FunctionName {
        &self.name
    }

    fn probe_index(&self, probe: &Probe) -> Option<usize> {
        self.probes
            .probes
            .iter()
            .position(|candidate| candidate.id == probe.id)
    }
}

impl LookFunction for DocumentFunction<'_> {
    fn predict(&self, xyz: Xyz) -> Ucs {
        self.target.eval(xyz)
    }

    fn exposure_origin_sd(&self) -> Option<looklab_model::file::ExposureOriginSd> {
        self.document.file.uncertainty.exposure_origin_sd
    }

    fn exposure_origin_set(&self) -> Option<looklab_model::file::ExposureOriginSetId> {
        self.document.file.uncertainty.exposure_origin_set
    }

    fn probe_uncertainty_method(&self) -> Option<looklab_model::file::ProbeUncertaintyMethod> {
        let uncertainty = &self.document.uncertainty;
        (uncertainty.probe_cov_post.is_some() || uncertainty.probe_cov.is_some())
            .then_some(self.document.file.uncertainty.probe_uncertainty_method)
    }

    fn calibration_covariance_state(
        &self,
    ) -> Option<looklab_model::file::CalibrationCovarianceState> {
        self.probe_uncertainty_method()
            .map(|_| self.document.file.uncertainty.calibration_covariance)
    }

    fn fit_covariance_state(&self) -> Option<looklab_model::file::FitCovarianceState> {
        self.probe_uncertainty_method()
            .map(|_| self.document.file.uncertainty.fit_covariance)
    }

    fn band_covariance(&self, probe: &Probe) -> Option<Covariance3> {
        let covariance = self.covariance(probe)?;
        let index = self.probe_index(probe)?;
        let Some(sampling) = self
            .document
            .uncertainty
            .probe_sampling_covariance
            .get(index)
        else {
            return Some(covariance);
        };
        let meat = if self.document.uncertainty.probe_cov_post.is_some() {
            sampling.post
        } else {
            sampling.pre
        };
        Some(covariance.with_sampling_band(self.document.file.uncertainty.band_factor, meat))
    }

    fn covariance(&self, probe: &Probe) -> Option<Covariance3> {
        let uncertainty = &self.document.uncertainty;
        let covariance = uncertainty
            .probe_cov_post
            .as_ref()
            .or(uncertainty.probe_cov.as_ref())?;
        let index = self.probe_index(probe)?;
        let values = covariance.values.get(index * 9..index * 9 + 9)?;
        Some(Covariance3 {
            jj: values[0],
            ja: values[1],
            jb: values[2],
            aa: values[4],
            ab: values[5],
            bb: values[8],
        })
    }

    fn support(&self, probe: &Probe) -> Support {
        if !self.document.file.uncertainty.fit_covariance.is_complete() {
            return Support::Unsupported;
        }
        let Some(index) = self.probe_index(probe) else {
            return Support::Supported;
        };
        let Some(value) = self
            .document
            .uncertainty
            .support
            .as_ref()
            .and_then(|mask| mask.values.get(index))
        else {
            return Support::Supported;
        };
        if *value > 0.5 {
            Support::Supported
        } else {
            Support::Unsupported
        }
    }

    fn layer_values(&self, input: &LookInput) -> Option<LayerValues> {
        self.target.layers().map(|look| look.layer_values(input))
    }

    fn look(&self) -> Option<&looklab_model::Look> {
        self.target.layers()
    }
}
