//! The sender: leases due recipients, picks a mailbox under its daily cap,
//! renders the step, reserves the send, delivers it and moves the recipient
//! on. The caller drives it on a timer; nothing here owns a runtime.

use super::gate;
use super::identities::IdentityServiceImpl;
use super::links::{LinkAction, SignedLinks};
use super::models::{
    Campaign, CampaignError, CampaignStatus, DeliveryError, DueRecipient, FirstSend,
    MAX_SEND_ATTEMPTS, Mailbox, OutboundEmail, RecipientUpdate, ReplyClaim, ReplyDelivery,
    ReplyDraftRequest, ReplyDraftStatus, ReplyDraftText, Reservation, SendRecord, SendStatus,
    SenderMailbox, SenderUsage, Step, TestSend, TestSendOutcome, TestSent,
};
use super::ports::{
    BoxFuture, ContactDirectory, IdentityRepo, Outbox, ReplyDrafter, ReplySender, SecretCipher,
    SenderRepo, TestSender,
};
use super::schedule::{SendWindow, parse_zone};
use super::service::{CampaignServiceImpl, row_contact, storage};
use super::template::{self, MergeFields};
use chrono::{DateTime, Duration, Utc};
use databases::domain::models::{ColumnDetail, ColumnId, RowId};
use databases::domain::storage::{DatabaseStorageService, StorageRowsQuery};
use entity_access::domain::ports::{AccessibleCampaigns, EntityAccessService};
use macro_event_broker::MacroEventBroker;
use macro_user_id::user_id::MacroUserIdStr;
use models_properties::service::property_option::PropertyOptionValue;
use models_properties::service::property_value::PropertyValue;
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

/// How the sender paces itself.
#[derive(Debug, Clone, Copy)]
pub struct SenderLimits {
    /// Recipients leased per pass.
    pub batch: u32,
    /// How long a lease holds before another pass may take the recipient.
    pub lease: Duration,
    /// Wait before a capped or unconfigured rotation is tried again.
    pub capacity_wait: Duration,
}

impl Default for SenderLimits {
    fn default() -> Self {
        Self {
            batch: 100,
            lease: Duration::minutes(15),
            capacity_wait: Duration::hours(1),
        }
    }
}

/// Campaign sending, composed from the campaign and identity services.
pub struct CampaignSender<R, D, A, C, B, IR, Ci, O> {
    campaigns: Arc<CampaignServiceImpl<R, D, A, C, B>>,
    identities: Arc<IdentityServiceImpl<IR, Ci, O>>,
    links: Option<SignedLinks>,
    limits: SenderLimits,
    drafter: Option<Arc<dyn ReplyDrafter>>,
}

/// Queued replies written per maintenance pass.
const DRAFTS_PER_PASS: u32 = 20;

/// Ask the drafter for each request. Text worth storing is returned; None (no
/// text, a blank body, or a failure) defers the draft without stopping the pass.
async fn write_drafts(
    drafter: &dyn ReplyDrafter,
    requests: Vec<ReplyDraftRequest>,
) -> Vec<(Uuid, Option<ReplyDraftText>)> {
    let mut out = Vec::with_capacity(requests.len());
    for request in requests {
        let text = match drafter.draft(&request).await {
            Ok(Some(text)) if !text.body.trim().is_empty() => Some(text),
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(draft_id = %request.id, error = ?error, "reply draft failed");
                None
            }
        };
        out.push((request.id, text));
    }
    out
}

/// Which mailbox a recipient's step goes out from.
enum Pick {
    /// The first email's mailbox, in its thread.
    Thread(usize),
    /// The least-used mailbox; a new thread.
    Fresh(usize),
    /// Every mailbox is at its cap or unusable.
    Full,
}

fn pick(usage: &[SenderUsage], first: Option<&FirstSend>) -> Pick {
    let usable =
        |usage: &SenderUsage| usage.owner.is_some() && usage.sent_today < usage.sender.daily_cap;
    if let Some(mailbox) = first.and_then(|first| first.mailbox)
        && let Some(index) = usage
            .iter()
            .position(|usage| usage.sender.mailbox == mailbox && usage.owner.is_some())
    {
        // Follow-ups wait for their thread's mailbox rather than switch.
        return if usable(&usage[index]) {
            Pick::Thread(index)
        } else {
            Pick::Full
        };
    }
    usage
        .iter()
        .enumerate()
        .filter(|(_, usage)| usable(usage))
        .min_by(|(_, a), (_, b)| {
            let load = |usage: &SenderUsage| {
                f64::from(usage.sent_today) / f64::from(usage.sender.daily_cap)
            };
            load(a).total_cmp(&load(b))
        })
        .map_or(Pick::Full, |(index, _)| Pick::Fresh(index))
}

/// A cell as merge-field text.
fn cell_text(value: &PropertyValue, column: &ColumnDetail) -> Option<String> {
    Some(match value {
        PropertyValue::Str(text) => text.clone(),
        PropertyValue::Num(number) => number.to_string(),
        PropertyValue::Bool(value) => if *value { "Yes" } else { "No" }.into(),
        PropertyValue::Date(date) => date.at().format("%B %-d, %Y").to_string(),
        PropertyValue::Link(links) => links.join(", "),
        PropertyValue::SelectOption(ids) => ids
            .iter()
            .filter_map(|id| {
                column
                    .definition
                    .property_options
                    .iter()
                    .find(|option| option.id == *id)
            })
            .map(|option| match &option.value {
                PropertyOptionValue::String(text) => text.clone(),
                PropertyOptionValue::Number(number) => number.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", "),
        _ => return None,
    })
}

/// `Re: ` once.
fn reply_subject(subject: &str) -> String {
    let subject = subject.trim();
    if subject
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("re:"))
    {
        subject.to_string()
    } else {
        format!("Re: {subject}")
    }
}

/// Wait before retrying a transient failure: 15 minutes, doubling, at most 6 hours.
fn backoff(attempts: u16) -> Duration {
    Duration::minutes((15_i64 << attempts.min(5)).min(6 * 60))
}

/// The domain of an address, for Message-IDs.
fn domain(address: &str) -> &str {
    address
        .rsplit_once('@')
        .map_or("localhost", |(_, domain)| domain)
}

/// One campaign's working set for a pass.
struct Batch<'a> {
    campaign: &'a Campaign,
    steps: &'a [Step],
    window: SendWindow,
    columns: HashMap<ColumnId, &'a ColumnDetail>,
    cells: HashMap<RowId, HashMap<ColumnId, PropertyValue>>,
    usage: Vec<SenderUsage>,
    mailboxes: HashMap<SenderMailbox, Option<Mailbox>>,
}

impl<R, D, A, C, B, IR, Ci, O> CampaignSender<R, D, A, C, B, IR, Ci, O>
where
    R: SenderRepo,
    D: DatabaseStorageService,
    A: EntityAccessService + AccessibleCampaigns,
    C: ContactDirectory,
    B: MacroEventBroker,
    IR: IdentityRepo,
    Ci: SecretCipher,
    O: Outbox,
{
    /// Compose at the application root. Without links, email carries no
    /// unsubscribe link or open pixel.
    pub fn new(
        campaigns: Arc<CampaignServiceImpl<R, D, A, C, B>>,
        identities: Arc<IdentityServiceImpl<IR, Ci, O>>,
        links: Option<SignedLinks>,
        limits: SenderLimits,
    ) -> Self {
        Self {
            campaigns,
            identities,
            links,
            limits,
            drafter: None,
        }
    }

    /// Write queued reply drafts with `drafter`. Without one, drafts stay
    /// pending until a person or the agent toolset writes them.
    #[must_use]
    pub fn with_reply_drafter(mut self, drafter: Arc<dyn ReplyDrafter>) -> Self {
        self.drafter = Some(drafter);
        self
    }

    /// Fill queued reply drafts. A draft is only ever stored for review;
    /// nothing here sends mail. A failure defers that draft, not the pass.
    async fn draft_replies(&self) -> Result<(), CampaignError> {
        let Some(drafter) = &self.drafter else {
            return Ok(());
        };
        let pending = self
            .repo()
            .pending_reply_drafts(DRAFTS_PER_PASS)
            .await
            .map_err(storage)?;
        for (id, text) in write_drafts(drafter.as_ref(), pending).await {
            match text {
                Some(text) => {
                    self.repo()
                        .fill_reply_draft(id, &text)
                        .await
                        .map_err(storage)?;
                }
                None => self.repo().defer_reply_draft(id).await.map_err(storage)?,
            }
        }
        Ok(())
    }

    fn repo(&self) -> &R {
        &self.campaigns.repo
    }

    /// Record replies and bounces, enroll rows added to active campaigns and
    /// complete finished ones.
    #[tracing::instrument(skip(self), err)]
    pub async fn maintain(&self) -> Result<(), CampaignError> {
        // Replies and bounces arrive days after a send; follow-ups wait
        // longer still, so a month covers every sequence that is running.
        let since = Utc::now() - Duration::days(30);
        let replied = self.repo().detect_replies(since).await.map_err(storage)?;
        let bounced = self.repo().detect_bounces(since).await.map_err(storage)?;
        if replied + bounced > 0 {
            tracing::info!(replied, bounced, "campaign responses recorded");
        }
        if let Err(error) = self.draft_replies().await {
            tracing::warn!(error = ?error, "reply drafting pass failed");
        }
        if let Err(error) = self.sync_provider_activity().await {
            tracing::warn!(error = ?error, "SendGrid activity sync failed");
        }
        let ids = self.repo().active_campaigns().await.map_err(storage)?;
        for campaign in self.repo().get_many(&ids).await.map_err(storage)? {
            let first_delay = self
                .repo()
                .steps(campaign.id)
                .await
                .map_err(storage)?
                .first()
                .map_or(0, |step| step.delay_minutes);
            if let Err(error) = self.campaigns.enroll_rows(&campaign, first_delay).await {
                tracing::warn!(campaign_id = %campaign.id, error = ?error, "campaign enrollment failed");
                continue;
            }
            self.repo()
                .complete_if_done(campaign.id)
                .await
                .map_err(storage)?;
        }
        Ok(())
    }

    /// Pull delivered, opened, clicked and not-delivered states of recent
    /// SendGrid sends from SendGrid's Email Activity. At most every ten
    /// minutes: the API allows 6 requests a minute and keeps a few days.
    async fn sync_provider_activity(&self) -> Result<(), CampaignError> {
        use std::sync::atomic::{AtomicI64, Ordering};
        static LAST: AtomicI64 = AtomicI64::new(0);
        let now = Utc::now();
        if now.timestamp() - LAST.load(Ordering::Relaxed) < 600 {
            return Ok(());
        }
        LAST.store(now.timestamp(), Ordering::Relaxed);
        let since = now - Duration::days(3);
        let senders = self
            .repo()
            .recent_sendgrid_identities(since)
            .await
            .map_err(storage)?;
        for (identity_id, owner) in senders {
            let Some(credentials) = self.identities.credentials(&owner, identity_id).await? else {
                continue;
            };
            let activity = match self
                .identities
                .outbox
                .sendgrid_activity(
                    &credentials.secret,
                    &credentials.identity.from_email,
                    since,
                )
                .await
            {
                Ok(activity) => activity,
                Err(error) => {
                    tracing::warn!(%identity_id, error = ?error, "SendGrid activity unavailable");
                    continue;
                }
            };
            if activity.is_empty() {
                continue;
            }
            let matched = self
                .repo()
                .apply_provider_activity(&activity)
                .await
                .map_err(storage)?;
            tracing::info!(%identity_id, messages = activity.len(), matched, "SendGrid activity synced");
        }
        Ok(())
    }

    /// Send what is due; returns how many recipients were leased, so the
    /// caller can run again at once when the batch was full.
    #[tracing::instrument(skip(self), err)]
    pub async fn send_due(&self, now: DateTime<Utc>) -> Result<usize, CampaignError> {
        let due = self
            .repo()
            .claim_due(now, now + self.limits.lease, self.limits.batch)
            .await
            .map_err(storage)?;
        let leased = due.len();
        let mut by_campaign: HashMap<Uuid, Vec<DueRecipient>> = HashMap::new();
        for recipient in due {
            by_campaign
                .entry(recipient.campaign_id)
                .or_default()
                .push(recipient);
        }
        for (id, recipients) in by_campaign {
            // A failed campaign leaves its leases to expire and come due again.
            if let Err(error) = self.send_campaign(id, recipients, now).await {
                tracing::error!(campaign_id = %id, error = ?error, "campaign send pass failed");
            }
        }
        Ok(leased)
    }

    async fn send_campaign(
        &self,
        id: Uuid,
        recipients: Vec<DueRecipient>,
        now: DateTime<Utc>,
    ) -> Result<(), CampaignError> {
        let Some(campaign) = self.repo().get_many(&[id]).await.map_err(storage)?.pop() else {
            return Ok(());
        };
        if campaign.status != CampaignStatus::Active || campaign.trashed_at.is_some() {
            return Ok(());
        }
        let steps = self.repo().steps(id).await.map_err(storage)?;
        let table = self.campaigns.recipient_table(&campaign).await?;
        let rows: Vec<RowId> = recipients
            .iter()
            .map(|recipient| recipient.row_id)
            .collect();
        let cells = self
            .campaigns
            .databases
            .storage_row_cells(campaign.database_id, campaign.table_id, &rows)
            .await?
            .into_iter()
            .map(|row| (row.row_id, row.cells))
            .collect();
        let mut batch = Batch {
            campaign: &campaign,
            steps: &steps,
            window: SendWindow::from_settings(&campaign.settings)?,
            columns: table
                .columns
                .iter()
                .map(|column| (column.column.id, column))
                .collect(),
            cells,
            usage: self
                .repo()
                .sender_usage(id, now - Duration::days(1))
                .await
                .map_err(storage)?,
            mailboxes: HashMap::new(),
        };
        for recipient in recipients {
            if let Err(error) = self.send_one(&mut batch, &recipient, now).await {
                tracing::error!(campaign_id = %id, row_id = ?recipient.row_id, error = ?error, "campaign send failed");
            }
        }
        Ok(())
    }

    /// The delivery mailbox of a rotation slot, resolved once per pass.
    async fn mailbox(
        &self,
        batch: &mut Batch<'_>,
        index: usize,
    ) -> Result<Option<Mailbox>, CampaignError> {
        let usage = &batch.usage[index];
        let key = usage.sender.mailbox;
        if let Some(mailbox) = batch.mailboxes.get(&key) {
            return Ok(mailbox.clone());
        }
        let owner = usage.owner.clone();
        let mailbox = self.resolve_mailbox(key, owner).await?;
        if mailbox.is_none() {
            // Unusable for the rest of the pass.
            batch.usage[index].owner = None;
        }
        batch.mailboxes.insert(key, mailbox.clone());
        Ok(mailbox)
    }

    /// The deliverable mailbox behind a sender slot, or `None` when its inbox
    /// is disconnected or its identity is gone.
    async fn resolve_mailbox(
        &self,
        key: SenderMailbox,
        owner: Option<String>,
    ) -> Result<Option<Mailbox>, CampaignError> {
        let Some(owner) = owner else {
            return Ok(None);
        };

        Ok(match key {
            SenderMailbox::Link { link_id } => MacroUserIdStr::try_from(owner)
                .ok()
                .map(|owner| Mailbox::Inbox { link_id, owner }),
            SenderMailbox::Identity { identity_id } => self
                .identities
                .credentials(&owner, identity_id)
                .await?
                .map(Mailbox::Identity),
        })
    }

    /// Send a reviewed reply draft from the mailbox the recipient's thread
    /// went out from, in that thread. The draft is marked sent before
    /// delivery, so a repeated request sends nothing; a delivery that
    /// definitely failed returns it to ready, while an uncertain one stays
    /// sent because it may have arrived.
    #[tracing::instrument(skip_all, fields(campaign_id = %campaign.id, draft_id = %draft_id), err)]
    pub async fn send_reply(&self, campaign: &Campaign, draft_id: Uuid) -> Result<(), CampaignError> {
        if campaign.trashed_at.is_some() {
            return Err(CampaignError::NotFound);
        }

        let claim = self
            .repo()
            .claim_reply_draft(campaign.id, draft_id)
            .await
            .map_err(storage)?;
        let draft = match claim {
            ReplyClaim::Claimed(draft) => draft,
            ReplyClaim::NotFound => return Err(CampaignError::NotFound),
            ReplyClaim::NotReady(ReplyDraftStatus::Pending) => {
                return Err(CampaignError::Conflict("This draft has no text yet"));
            }
            ReplyClaim::NotReady(_) => {
                return Err(CampaignError::Conflict(
                    "This draft was already sent or dismissed",
                ));
            }
        };

        let outcome = self.deliver_reply(campaign, &draft).await;
        let uncertain = matches!(
            outcome,
            Err(CampaignError::Delivery(DeliveryError::Uncertain(_)))
        );
        if outcome.is_err() && !uncertain {
            self.repo()
                .release_reply_draft(draft.id)
                .await
                .map_err(storage)?;
        }
        outcome
    }

    async fn deliver_reply(
        &self,
        campaign: &Campaign,
        draft: &ReplyDelivery,
    ) -> Result<(), CampaignError> {
        let Some(key) = draft.mailbox else {
            return Err(CampaignError::Invalid(
                "The mailbox this thread went out from was deleted",
            ));
        };

        // The owner of the slot that sent the thread, if it is still on the
        // campaign.
        let owner = self
            .repo()
            .sender_usage(campaign.id, Utc::now() - Duration::days(1))
            .await
            .map_err(storage)?
            .into_iter()
            .find(|usage| usage.sender.mailbox == key)
            .and_then(|usage| usage.owner);
        let Some(mailbox) = self.resolve_mailbox(key, owner).await? else {
            return Err(CampaignError::Invalid(
                "Reconnect the mailbox this thread went out from, or add it back to the campaign, to send this reply",
            ));
        };

        let subject = if draft.subject.trim().is_empty() {
            let thread_subject = draft
                .inbound_subject
                .as_deref()
                .or(draft.sent_subject.as_deref())
                .unwrap_or_default();
            reply_subject(thread_subject)
        } else {
            draft.subject.trim().to_string()
        };
        let body_text = draft.body.trim().to_string();
        if let Err(reasons) = gate::check(&draft.recipient_email, &subject, &body_text) {
            return Err(CampaignError::Delivery(DeliveryError::Rejected(format!(
                "This reply would be blocked before sending: {}",
                reasons.join("; ")
            ))));
        }

        // A connected inbox answers the recipient's own message; SMTP and
        // SendGrid thread on the campaign email's Message-ID.
        let (replying_to, in_reply_to, rfc_message_id) = match &mailbox {
            Mailbox::Inbox { .. } => (Some(draft.inbound_message_id), None, None),
            Mailbox::Identity(credentials) => (
                None,
                draft.rfc_message_id.clone(),
                Some(format!(
                    "<{}@{}>",
                    draft.id,
                    domain(&credentials.identity.from_email)
                )),
            ),
        };
        let email = OutboundEmail {
            send_id: draft.id,
            to_email: draft.recipient_email.clone(),
            to_name: draft.recipient_name.clone(),
            subject,
            body_html: template::text_to_html(&body_text),
            body_text,
            body_macro: None,
            rfc_message_id,
            replying_to,
            in_reply_to,
            unsubscribe_url: None,
            cc: campaign.settings.cc.clone().unwrap_or_default(),
            campaign_id: Some(campaign.id),
            step_id: None,
            // A personal answer carries no open pixel or rewritten links.
            track: false,
        };
        self.identities
            .outbox
            .deliver(&mailbox, &email)
            .await
            .map_err(CampaignError::Delivery)?;
        Ok(())
    }

    /// The recipient's next state after `step` went out at `now`.
    fn advance(
        &self,
        batch: &Batch<'_>,
        recipient: &DueRecipient,
        step: &Step,
        now: DateTime<Utc>,
    ) -> RecipientUpdate {
        match batch
            .steps
            .iter()
            .find(|next| next.position > step.position)
        {
            Some(next) => {
                let window = match recipient.time_zone.as_deref().and_then(parse_zone) {
                    Some(zone) => batch.window.in_zone(zone),
                    None => batch.window,
                };
                RecipientUpdate::Advance {
                    position: next.position,
                    at: Some(window.next_open(now + Duration::minutes(next.delay_minutes.into()))),
                }
            }
            None => RecipientUpdate::Advance {
                position: step.position + 1,
                at: None,
            },
        }
    }

    async fn finalize(
        &self,
        recipient: &DueRecipient,
        send: Option<(Uuid, SendRecord)>,
        update: RecipientUpdate,
    ) -> Result<(), CampaignError> {
        self.repo()
            .finalize(
                send,
                recipient.campaign_id,
                recipient.row_id,
                recipient.position,
                update,
            )
            .await
            .map_err(storage)
    }

    fn render(
        &self,
        batch: &Batch<'_>,
        recipient: &DueRecipient,
        step: &Step,
        send_id: Uuid,
    ) -> Result<(String, String, String, Option<String>), CampaignError> {
        let mut fields = MergeFields::default();
        if let Some(cells) = batch.cells.get(&recipient.row_id) {
            for (column_id, value) in cells {
                if let Some(column) = batch.columns.get(column_id)
                    && let Some(text) = cell_text(value, column)
                {
                    fields.insert(column.name(), text);
                }
            }
        }
        // Built-ins win over columns of the same name.
        fields.merge(MergeFields::for_recipient(
            &recipient.email,
            recipient.name.as_deref(),
        ));
        let unsubscribe = self
            .links
            .as_ref()
            .map(|links| links.url(LinkAction::Unsubscribe, send_id));
        fields.insert("unsubscribe link", unsubscribe.clone().unwrap_or_default());
        let first_subject = recipient
            .first
            .as_ref()
            .and_then(|first| first.subject.clone());
        let subject = if step.subject.trim().is_empty() {
            match first_subject {
                Some(subject) => reply_subject(&subject),
                None => {
                    let opening = batch.steps.first().map_or("", |step| step.subject.as_str());
                    template::render(opening, &fields, false)?
                }
            }
        } else {
            template::render(&step.subject, &fields, false)?
        };
        let mut html = template::render(&step.body_html, &fields, true)?;
        let text = match &step.body_text {
            Some(text) if !text.trim().is_empty() => template::render(text, &fields, false)?,
            _ => email_utils::body_parsed::html_to_plaintext(&html).unwrap_or_default(),
        };
        if batch.campaign.settings.track_opens
            && let Some(links) = &self.links
        {
            html.push_str(&format!(
                r#"<img src="{}" width="1" height="1" alt="" style="display:none">"#,
                links.url(LinkAction::Open, send_id)
            ));
        }
        Ok((subject, html, text, unsubscribe))
    }

    /// Mail the campaign's emails, rendered with one recipient row's fields,
    /// to `request.to_email`, each subject marked "[TEST]". Nothing is
    /// reserved or recorded, no one is enrolled, and the mail carries no open
    /// pixel or unsubscribe header. The same pre-send checks as a real send
    /// apply, so a test that would be blocked is refused here too.
    #[tracing::instrument(skip(self, request, to), fields(campaign_id = %campaign.id), err)]
    pub async fn test_send(
        &self,
        campaign: &Campaign,
        request: &TestSend,
        to: &str,
    ) -> Result<TestSendOutcome, CampaignError> {
        let to = to.trim();
        if !gate::valid_address(to) {
            return Err(CampaignError::Invalid(
                "Enter one email address to send the test to",
            ));
        }
        if campaign.trashed_at.is_some() {
            return Err(CampaignError::NotFound);
        }
        let steps = self.repo().steps(campaign.id).await.map_err(storage)?;
        let chosen: Vec<Step> = steps
            .iter()
            .filter(|step| request.step_id.is_none_or(|id| step.id == id))
            .cloned()
            .collect();
        if chosen.is_empty() {
            return Err(CampaignError::Invalid(if steps.is_empty() {
                "Write the campaign's first email before sending a test"
            } else {
                "That email is not in the campaign"
            }));
        }
        let table = self.campaigns.recipient_table(campaign).await?;
        let page = self
            .campaigns
            .databases
            .storage_rows(
                campaign.database_id,
                campaign.table_id,
                StorageRowsQuery {
                    row_ids: request.row_id.map(|id| vec![id]),
                    ..Default::default()
                },
            )
            .await?;
        let row = match request.row_id {
            Some(id) => Some(
                page.rows
                    .into_iter()
                    .find(|row| row.row_id == id)
                    .ok_or(CampaignError::Invalid(
                        "That recipient row is not in the campaign",
                    ))?,
            ),
            None => page.rows.into_iter().next(),
        };
        let Some(row) = row else {
            return Err(CampaignError::Invalid(
                "Add at least one recipient so the test can fill in their details",
            ));
        };
        let sample = match row_contact(&row, campaign.primary_column_id) {
            Some(contact) => self
                .campaigns
                .contacts
                .contact_addresses(campaign.team_id, &[contact])
                .await
                .map_err(storage)?
                .remove(&contact),
            None => None,
        };
        // Tests never carry the open pixel.
        let mut quiet = campaign.clone();
        quiet.settings.track_opens = false;
        let now = Utc::now();
        let mut batch = Batch {
            campaign: &quiet,
            steps: &steps,
            window: SendWindow::from_settings(&campaign.settings)?,
            columns: table
                .columns
                .iter()
                .map(|column| (column.column.id, column))
                .collect(),
            cells: HashMap::from([(row.row_id, row.cells.clone())]),
            usage: self
                .repo()
                .sender_usage(campaign.id, now - Duration::days(1))
                .await
                .map_err(storage)?,
            mailboxes: HashMap::new(),
        };
        let mut mailbox = None;
        for index in 0..batch.usage.len() {
            if let Some(found) = self.mailbox(&mut batch, index).await? {
                mailbox = Some(found);
                break;
            }
        }
        let Some(mailbox) = mailbox else {
            return Err(CampaignError::Invalid(
                "Add a connected mailbox or sending identity to the campaign before sending a test",
            ));
        };
        let recipient = DueRecipient {
            campaign_id: campaign.id,
            row_id: row.row_id,
            email: sample
                .as_ref()
                .map_or_else(|| to.to_string(), |address| address.email.clone()),
            name: sample.as_ref().and_then(|address| address.name.clone()),
            time_zone: None,
            position: 0,
            send_attempts: 0,
            first: None,
            opened_earlier: false,
        };
        let opening = steps.first().map(|step| step.id);
        let mut sent = Vec::with_capacity(chosen.len());
        for step in &chosen {
            let send_id = macro_uuid::generate_uuid_v7();
            let (subject, body_html, body_text, _) =
                self.render(&batch, &recipient, step, send_id)?;
            // A follow-up without its own subject replies in the first
            // email's thread.
            let subject = if step.subject.trim().is_empty() && Some(step.id) != opening {
                reply_subject(&subject)
            } else {
                subject
            };
            if let Err(reasons) = gate::check(to, &subject, &body_text) {
                return Err(CampaignError::Delivery(DeliveryError::Rejected(format!(
                    "Email {} would be blocked before sending: {}",
                    step.position,
                    reasons.join("; ")
                ))));
            }
            let advice = gate::lint(&subject, &body_text);
            let subject = format!("[TEST] {subject}");
            let rfc_message_id = match &mailbox {
                Mailbox::Identity(credentials) => Some(format!(
                    "<{send_id}@{}>",
                    domain(&credentials.identity.from_email)
                )),
                Mailbox::Inbox { .. } => None,
            };
            let email = OutboundEmail {
                send_id,
                to_email: to.to_string(),
                to_name: None,
                subject: subject.clone(),
                body_html,
                body_text,
                body_macro: None,
                rfc_message_id,
                replying_to: None,
                in_reply_to: None,
                unsubscribe_url: None,
                // A test goes to the tester alone: no CC, no tracking, no tags.
                cc: Vec::new(),
                campaign_id: None,
                step_id: None,
                track: false,
            };
            self.identities
                .outbox
                .deliver(&mailbox, &email)
                .await
                .map_err(CampaignError::Delivery)?;
            sent.push(TestSent {
                step_id: step.id,
                subject,
                to: to.to_string(),
                advice,
            });
        }
        Ok(TestSendOutcome {
            sent,
            sample_email: sample.map(|address| address.email),
        })
    }

    #[tracing::instrument(skip_all, fields(campaign_id = %recipient.campaign_id, position = recipient.position), err)]
    async fn send_one(
        &self,
        batch: &mut Batch<'_>,
        recipient: &DueRecipient,
        now: DateTime<Utc>,
    ) -> Result<(), CampaignError> {
        let Some(step) = batch
            .steps
            .iter()
            .find(|step| step.position == recipient.position)
            .cloned()
        else {
            // The sequence was shortened past this recipient.
            return self
                .finalize(
                    recipient,
                    None,
                    RecipientUpdate::Advance {
                        position: recipient.position,
                        at: None,
                    },
                )
                .await;
        };
        if !step.condition.is_met(recipient.opened_earlier) {
            // Nothing is sent, so the window does not apply: move on at once.
            let update = self.advance(batch, recipient, &step, now);
            return self.finalize(recipient, None, update).await;
        }
        let window = match recipient.time_zone.as_deref().and_then(parse_zone) {
            Some(zone) => batch.window.in_zone(zone),
            None => batch.window,
        };
        let open = window.next_open(now);
        if open > now + Duration::minutes(1) {
            return self
                .finalize(recipient, None, RecipientUpdate::Defer { at: open })
                .await;
        }
        let (index, thread) = match pick(&batch.usage, recipient.first.as_ref()) {
            Pick::Thread(index) => (index, true),
            Pick::Fresh(index) => (index, false),
            Pick::Full => {
                return self
                    .finalize(
                        recipient,
                        None,
                        RecipientUpdate::Defer {
                            at: window.next_open(now + self.limits.capacity_wait),
                        },
                    )
                    .await;
            }
        };
        let Some(mailbox) = self.mailbox(batch, index).await? else {
            // Lost this pass; the next one picks another mailbox.
            return Ok(());
        };
        let slot = batch.usage[index].sender.mailbox;
        let send_id = macro_uuid::generate_uuid_v7();
        let rfc_message_id = match &mailbox {
            Mailbox::Identity(credentials) => Some(format!(
                "<{send_id}@{}>",
                domain(&credentials.identity.from_email)
            )),
            Mailbox::Inbox { .. } => None,
        };
        let (subject, body_html, body_text, unsubscribe_url) =
            self.render(batch, recipient, &step, send_id)?;
        let reserved = self
            .repo()
            .reserve(&Reservation {
                id: send_id,
                campaign_id: recipient.campaign_id,
                step_id: step.id,
                row_id: recipient.row_id,
                recipient_email: recipient.email.clone(),
                mailbox: slot,
                rfc_message_id: rfc_message_id.clone(),
                subject: subject.clone(),
            })
            .await
            .map_err(storage)?;
        let advance = self.advance(batch, recipient, &step, now);
        let (send_id, mailbox, rfc_message_id) = if reserved.inserted {
            (send_id, mailbox, rfc_message_id)
        } else {
            match reserved.status {
                SendStatus::Sent | SendStatus::Uncertain => {
                    return self
                        .finalize(
                            recipient,
                            Some((reserved.id, SendRecord::Unchanged)),
                            advance,
                        )
                        .await;
                }
                SendStatus::Failed => {
                    return self
                        .finalize(
                            recipient,
                            Some((reserved.id, SendRecord::Unchanged)),
                            RecipientUpdate::Fail,
                        )
                        .await;
                }
                SendStatus::Reserved => {
                    // Email's admission is keyed by the attempt id, so the
                    // same inbox replays the first outcome.
                    let replay = matches!(
                        (reserved.mailbox, &mailbox),
                        (Some(SenderMailbox::Link { link_id }), Mailbox::Inbox { link_id: picked, .. })
                            if link_id == *picked
                    );
                    if !replay {
                        let record = SendRecord::Uncertain(
                            "Interrupted before the provider answered".into(),
                        );
                        return self
                            .finalize(recipient, Some((reserved.id, record)), advance)
                            .await;
                    }
                    (reserved.id, mailbox, reserved.rfc_message_id)
                }
            }
        };
        let (replying_to, in_reply_to) = match (&mailbox, thread, recipient.first.as_ref()) {
            (Mailbox::Inbox { .. }, true, Some(first)) => (first.email_message_id, None),
            (Mailbox::Identity(_), true, Some(first)) => (None, first.rfc_message_id.clone()),
            _ => (None, None),
        };
        if let Err(reasons) = gate::check(&recipient.email, &subject, &body_text) {
            // A mistake no sender wants: settle this recipient as failed, with why.
            let record =
                SendRecord::Failed(format!("Blocked before sending: {}", reasons.join("; ")));
            return self
                .finalize(recipient, Some((send_id, record)), RecipientUpdate::Fail)
                .await;
        }
        for advice in gate::lint(&subject, &body_text) {
            tracing::warn!(campaign_id = %recipient.campaign_id, advice, "campaign email style");
        }
        let email = OutboundEmail {
            send_id,
            to_email: recipient.email.clone(),
            to_name: recipient.name.clone(),
            subject,
            body_html,
            body_text,
            body_macro: None,
            rfc_message_id: rfc_message_id.clone(),
            replying_to,
            in_reply_to,
            unsubscribe_url,
            cc: batch.campaign.settings.cc.clone().unwrap_or_default(),
            campaign_id: Some(recipient.campaign_id),
            step_id: Some(step.id),
            track: batch.campaign.settings.track_opens,
        };
        let outcome = self.identities.outbox.deliver(&mailbox, &email).await;
        let (record, update) = match outcome {
            Ok(delivered) => {
                batch.usage[index].sent_today += 1;
                if let Some(provider_id) = &delivered.provider_message_id
                    && let Err(error) = self
                        .repo()
                        .record_provider_message(send_id, provider_id)
                        .await
                {
                    tracing::warn!(error = ?error, "provider message id not stored");
                }
                (
                    SendRecord::Sent {
                        email_message_id: delivered.email_message_id,
                        rfc_message_id: delivered.rfc_message_id.or(rfc_message_id),
                    },
                    advance,
                )
            }
            Err(DeliveryError::Rejected(error)) => {
                (SendRecord::Failed(error), RecipientUpdate::Fail)
            }
            Err(DeliveryError::Uncertain(error)) => {
                batch.usage[index].sent_today += 1;
                (SendRecord::Uncertain(error), advance)
            }
            Err(DeliveryError::Transient(error))
                if recipient.send_attempts + 1 >= MAX_SEND_ATTEMPTS =>
            {
                (SendRecord::Failed(error), RecipientUpdate::Fail)
            }
            Err(DeliveryError::Transient(error)) => {
                tracing::warn!(error = %error, "campaign send will be retried");
                // An inbox keeps its reservation so the retry replays the
                // same attempt; SMTP and SendGrid sent nothing.
                let record = match mailbox {
                    Mailbox::Inbox { .. } => SendRecord::Unchanged,
                    Mailbox::Identity(_) => SendRecord::Withdrawn,
                };
                (
                    record,
                    RecipientUpdate::Retry {
                        at: now + backoff(recipient.send_attempts),
                    },
                )
            }
        };
        self.finalize(recipient, Some((send_id, record)), update)
            .await
    }
}

impl<R, D, A, C, B, IR, Ci, O> TestSender for CampaignSender<R, D, A, C, B, IR, Ci, O>
where
    R: SenderRepo,
    D: DatabaseStorageService,
    A: EntityAccessService + AccessibleCampaigns,
    C: ContactDirectory,
    B: MacroEventBroker,
    IR: IdentityRepo,
    Ci: SecretCipher,
    O: Outbox,
{
    fn send_test<'a>(
        &'a self,
        campaign: &'a Campaign,
        request: &'a TestSend,
        to: &'a str,
    ) -> BoxFuture<'a, Result<TestSendOutcome, CampaignError>> {
        Box::pin(self.test_send(campaign, request, to))
    }
}

impl<R, D, A, C, B, IR, Ci, O> ReplySender for CampaignSender<R, D, A, C, B, IR, Ci, O>
where
    R: SenderRepo,
    D: DatabaseStorageService,
    A: EntityAccessService + AccessibleCampaigns,
    C: ContactDirectory,
    B: MacroEventBroker,
    IR: IdentityRepo,
    Ci: SecretCipher,
    O: Outbox,
{
    fn send_reply<'a>(
        &'a self,
        campaign: &'a Campaign,
        draft_id: Uuid,
    ) -> BoxFuture<'a, Result<(), CampaignError>> {
        Box::pin(CampaignSender::send_reply(self, campaign, draft_id))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::domain::models::Sender;
    use crate::domain::ports::BoxFuture;

    /// Answers by subject: "auto" gets nothing, "boom" fails, "blank" is empty.
    struct Fake;

    impl ReplyDrafter for Fake {
        fn draft<'a>(
            &'a self,
            request: &'a ReplyDraftRequest,
        ) -> BoxFuture<'a, Result<Option<ReplyDraftText>, CampaignError>> {
            Box::pin(async move {
                match request.inbound_subject.as_deref() {
                    Some("auto") => Ok(None),
                    Some("boom") => Err(CampaignError::Unavailable("down")),
                    Some("blank") => Ok(Some(ReplyDraftText {
                        subject: String::new(),
                        body: " ".into(),
                    })),
                    _ => Ok(Some(ReplyDraftText {
                        subject: "Re".into(),
                        body: format!("Hi {}", request.recipient_email),
                    })),
                }
            })
        }
    }

    fn request(subject: &str) -> ReplyDraftRequest {
        ReplyDraftRequest {
            id: Uuid::new_v4(),
            campaign_id: Uuid::new_v4(),
            recipient_email: "ada@example.com".into(),
            sent_subject: None,
            inbound_subject: Some(subject.into()),
            inbound_text: None,
            owner: "macro|owner@example.com".into(),
            campaign_name: "Test".into(),
            sent_body: None,
            sender_name: None,
            sender_email: None,
        }
    }

    #[tokio::test]
    async fn only_real_text_is_stored_and_failures_defer_the_draft() {
        let requests = vec![
            request("ok"),
            request("auto"),
            request("boom"),
            request("blank"),
        ];
        let ids: Vec<_> = requests.iter().map(|r| r.id).collect();
        let out = write_drafts(&Fake, requests).await;
        assert_eq!(out.iter().map(|(id, _)| *id).collect::<Vec<_>>(), ids);
        assert_eq!(
            out[0].1.as_ref().map(|t| t.body.as_str()),
            Some("Hi ada@example.com")
        );
        assert!(out[1..].iter().all(|(_, text)| text.is_none()));
    }

    fn slot(cap: u32, sent: u32, owned: bool) -> SenderUsage {
        SenderUsage {
            sender: Sender {
                mailbox: SenderMailbox::Link {
                    link_id: Uuid::new_v4(),
                },
                daily_cap: cap,
            },
            owner: owned.then(|| "macro|a@b.c".to_string()),
            sent_today: sent,
        }
    }

    #[test]
    fn fresh_sends_go_to_the_least_loaded_usable_mailbox() {
        let usage = [
            slot(10, 9, true),
            slot(100, 20, true),
            slot(100, 0, false),
            slot(5, 5, true),
        ];
        assert!(matches!(pick(&usage, None), Pick::Fresh(1)));
    }

    #[test]
    fn follow_ups_wait_for_their_threads_mailbox() {
        let usage = [slot(10, 10, true), slot(100, 0, true)];
        let first = FirstSend {
            mailbox: Some(usage[0].sender.mailbox),
            email_message_id: None,
            rfc_message_id: None,
            subject: Some("Hi".into()),
        };
        assert!(matches!(pick(&usage, Some(&first)), Pick::Full));
        let gone = FirstSend {
            mailbox: None,
            ..first
        };
        assert!(matches!(pick(&usage, Some(&gone)), Pick::Fresh(1)));
    }

    #[test]
    fn reply_subjects_and_backoff() {
        assert_eq!(reply_subject("Hello"), "Re: Hello");
        assert_eq!(reply_subject("RE: Hello"), "RE: Hello");
        assert_eq!(backoff(0), Duration::minutes(15));
        assert_eq!(backoff(9), Duration::hours(6));
    }
}
