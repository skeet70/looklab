// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_trust::{
    CredentialId, EffectiveContributorId, SerialLink, resolve_effective_contributors,
};
use looklab_upload::CaptureMonth;

use super::*;

#[derive(Default)]
pub struct HoldoutIdentity(BTreeMap<CredentialId, EffectiveContributorId>);

impl HoldoutIdentity {
    pub async fn load(conn: &mut SqliteConnection) -> Result<Self> {
        let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT DISTINCT credential_id, serial_hmac FROM contributions WHERE serial_hmac IS NOT NULL",
        ).fetch_all(conn).await?;
        let links = rows
            .into_iter()
            .map(|(credential, hmac)| {
                Ok(SerialLink {
                    credential: trust_id(credential)?,
                    hmac: looklab_meta::SerialHmac::from_bytes(hmac.try_into().map_err(|_| {
                        StoreError::InvalidInput("serial HMAC is not 32 bytes".to_owned())
                    })?),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self(resolve_effective_contributors([], &links)))
    }

    pub fn stored_unit(
        &self,
        credential: CredentialId,
        body: &BodyId,
        meta: &str,
    ) -> Result<HoldoutUnit> {
        #[derive(Deserialize)]
        struct StoredMonth {
            capture_month: Option<CaptureMonth>,
        }
        let month = serde_json::from_str::<StoredMonth>(meta)?.capture_month;
        Ok(self.unit_for(credential, body, month))
    }

    #[must_use]
    pub fn unit_for(
        &self,
        credential: CredentialId,
        body: &BodyId,
        month: Option<CaptureMonth>,
    ) -> HoldoutUnit {
        let contributor = self
            .0
            .get(&credential)
            .copied()
            .unwrap_or_else(|| credential.into());
        let mut hash = Sha256::new();
        hash.update(b"looklab/reserved-contributor-body-month/v1\0");
        hash.update(contributor.representative().to_u128().to_be_bytes());
        hash.update(body.as_str().as_bytes());
        hash.update([0]);
        hash.update(month.map_or(0, CaptureMonth::year).to_be_bytes());
        hash.update([month.map_or(0, CaptureMonth::month)]);
        HoldoutUnit(hash.finalize().into())
    }
}

fn trust_id(credential: String) -> Result<CredentialId> {
    let credential = crate::CredentialId::try_from(credential)
        .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
    crate::admin::trust_id(&credential).map_err(|error| StoreError::InvalidInput(error.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct HoldoutUnit([u8; 32]);

impl HoldoutUnit {
    #[must_use]
    pub fn is_reserved(self) -> bool {
        self.0[0] < 32
    }

    #[must_use]
    pub fn key(self) -> [u8; 32] {
        self.0
    }

    pub fn group(self) -> Result<EvidenceGroupId> {
        EvidenceGroupId::new(format!(
            "holdout-{}",
            Sha256Hex::from_bytes(self.0).to_hex()
        ))
    }
}

impl HoldoutIdentity {
    pub async fn read_images(
        &self,
        conn: &mut SqliteConnection,
        body: &BodyId,
        images: &BTreeSet<ImageRef>,
    ) -> Result<BTreeMap<ImageRef, (HoldoutUnit, EvidenceGroupId)>> {
        let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT i.id, c.credential_id, i.meta, i.rerender_group
             FROM json_each(?) refs JOIN contribution_images i ON i.id = refs.value
             JOIN contributions c ON c.id = i.contribution_id WHERE c.body_id = ?",
        )
        .bind(serde_json::to_string(images)?)
        .bind(body.as_str())
        .fetch_all(conn)
        .await?;
        rows.into_iter()
            .map(|(image, credential, meta, capture)| {
                let unit = self.stored_unit(trust_id(credential)?, body, &meta)?;
                let group = EvidenceGroupId::new(
                    capture.map_or_else(|| image.clone(), |group| format!("rerender-{group}")),
                )?;
                Ok((ImageRef::new(image)?, (unit, group)))
            })
            .collect()
    }
}
