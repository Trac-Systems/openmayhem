use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Unchecked,
    StructurallyValid,
    RecheckRequired,
}

/// Exact unsigned public declaration to bind a later invoice/challenge. This
/// is not proof of identity, payment, unused entitlement or publication success.
#[derive(Serialize)]
pub struct AdmissionHandoff {
    pub initial_operation: ProxyOperation,
    pub initial_operation_digest: String,
}
#[derive(Serialize)]
pub struct Review {
    pub schema_version: u32,
    pub lane: ProxyLane,
    pub kind: &'static str,
    pub draft_id: Digest,
    pub revision: u64,
    pub state: State,
    pub claim_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_update_from: Option<u32>,
    pub probe_status: &'static str,
    pub probe: Option<ProbeReport>,
    pub admission_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission: Option<AdmissionReport>,
    pub publication_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication: Option<PublicationReport>,
    pub serving_status: &'static str,
    pub network: Identity,
    pub provider_pubkey: Digest,
    pub market: ProxyMarketDescriptor,
    pub membership: ProxyMembership,
    pub offers: Vec<ProxyOffer>,
    pub contract: mayhem_proto::EndpointFamilyContract,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe: Option<crate::recipe::Review>,
    pub settlement_policy: ProxySettlementPolicy,
    pub settlement_policy_hash: String,
    pub admission_handoff: Option<AdmissionHandoff>,
}
impl Record {
    pub(super) fn review(&self) -> Result<Review> {
        self.validate()?;
        let current = self.input.connection();
        let state = if !current.is_ok_and(|c| c == self.connection) {
            State::RecheckRequired
        } else if self.checked.is_some() {
            State::StructurallyValid
        } else {
            State::Unchecked
        };
        let operation = self.input.operation();
        let probe = self.probe.as_ref().map(|p| p.report(self)).transpose()?;
        let admission = self
            .admission
            .as_ref()
            .map(|a| a.report(self))
            .transpose()?;
        let publication = self
            .publication
            .as_ref()
            .map(|p| p.report(self))
            .transpose()?;
        // Once signed publication is retained, its original public plan owns
        // the initial-operation binding; never offer a replacement invoice intent.
        let handoff = if state == State::StructurallyValid && self.publication.is_none() {
            Some(AdmissionHandoff {
                initial_operation_digest: operation.digest().map_err(|_| Error::Invalid)?,
                initial_operation: operation,
            })
        } else {
            None
        };
        Ok(Review {
            schema_version: 1,
            lane: ProxyLane::Proxy,
            kind: "provider_setup_review",
            draft_id: self.id.clone(),
            revision: self.revision,
            state,
            claim_status: "operator_declared",
            context_update_from: self.context_from,
            probe_status: probe.as_ref().map_or("not_run", |p| p.status_name()),
            probe,
            admission_status: admission.as_ref().map_or("not_checked", |a| a.status),
            admission,
            publication_status: self.publication.as_ref().map_or("not_submitted", |p| {
                p.status(
                    publication
                        .as_ref()
                        .is_some_and(|v| v.for_current_configuration),
                )
            }),
            publication,
            serving_status: "not_started",
            network: self.input.network.clone(),
            provider_pubkey: self.input.provider_pubkey.clone(),
            market: self.input.market.clone(),
            membership: self.input.membership.clone(),
            offers: self.input.offers.clone(),
            contract: self.input.adapter.contract.clone(),
            recipe: self
                .input
                .adapter
                .recipe
                .as_ref()
                .map(|r| r.review())
                .transpose()
                .map_err(|_| Error::Invalid)?,
            settlement_policy: self.input.settlement_policy.clone(),
            settlement_policy_hash: self
                .input
                .settlement_policy
                .digest()
                .map_err(|_| Error::Invalid)?,
            admission_handoff: handoff,
        })
    }
}
