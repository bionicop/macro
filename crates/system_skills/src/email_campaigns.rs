//! System skill for building, testing, launching and reading email campaigns,
//! including the SendGrid rules learned from real sends.

use prompt::StaticPrompt;

use crate::SystemSkill;

static TITLE: &str = "Email Campaigns";

static INSTRUCTIONS: &str = r##"Follow this skill whenever the user asks to plan, write, build, test, launch, pause, check or report on an email campaign, a follow-up sequence, event outreach, or anything sent through SendGrid.

## Hard rules

1. **Never launch without the user's explicit go-ahead in this conversation.** Show them first: the emails, the sender (From), CC, the recipient count, and every problem `CheckCampaign` reports. Then quote their words in `LaunchCampaign`. "Looks good" about a draft is not a go-ahead to send.
2. **Order is always: build, `CheckCampaign`, a test send, the user reads the test, then launch.** You cannot send the test yourself: ask the user to open the campaign, press Launch, and use "Send a test" (it mails every email of the sequence, marked "[TEST]", to one address and records nothing). Never skip the test on a new campaign or after editing an email.
3. **No BCC, ever.** Company mail servers reject it ("550 ... Bcc Content Present") and quarantine the copies. Internal people go in the campaign's CC, and only the people the user named. Never add Reply-To unless asked.
4. **From is the person the mail is for, on their own address.** Mail sent on someone's behalf goes From their address, never a manager's or a shared one. Check From and CC before every test and launch, and say them back to the user.
5. **Use the user's text.** When the user gives the email text (often from an Excel row), keep it word for word. Change only what they agreed to: greeting name, event name, dates, formatting, signature. Report anything else you would change as a suggestion, do not apply it.
6. **Say what each number is.** "Sent" means the provider accepted it, not delivered. Mark every figure as measured, inferred or guessed.

## Writing the emails

- Greet one real first name ("Hi Priya,"). Never "Hi there," "Hi Dr.,", "Hi Mr.," or an empty name; with no usable name use "Dear Sir/Madam,".
- No em dashes, no "..", no placeholder text left in. Keep it short and plain; no hype words ("proven", "revolutionary", "game-changing").
- Spell product and event names exactly as the user does. Name one event per campaign; never mix two events in one email.
- A meeting ask names real dates computed from the send day and the user's time zone (for example "Wed 16, Thu 17 or Fri 18 Dec, any time IST"), never "next week" alone.
- A follow-up with an empty subject is sent as "Re:" in the same thread as the first email. That is the normal way to follow up; give a follow-up its own subject only when the user wants a new thread.
- Merge fields must exist on the recipient table. `CheckCampaign` reports unknown ones; fix them before the test.

## Senders and SendGrid

- A sender is a connected Gmail/Outlook inbox, an SMTP login, or a SendGrid sender. `GetCampaign` shows a campaign's senders and `ListInboxes` the user's connected inboxes; SMTP and SendGrid senders are added by the user under the campaign's Senders step. Use the one the user named, and say its From address back to them.
- SendGrid sends only from an **authenticated domain** or a verified single sender. Anything else is refused with 403. The From domain should match the domain whose links are branded, so SPF, DKIM and DMARC align.
- One SendGrid key per person. Never use or suggest another person's key, and never send for a domain the key's owner does not own. IT approves new keys.
- Never print, repeat or store an API key in a message, document or memory.
- SendGrid's suppression lists (bounces, spam reports, invalid addresses, unsubscribes) are checked before every send; those people are skipped and shown with the reason. Removing someone from a suppression list is the user's decision, never yours.
- **Replies are only seen in a mailbox connected to Macro.** SendGrid cannot see replies. If a SendGrid campaign's From address is not also connected as an inbox (Gmail or Outlook sign-in), stop-on-reply cannot work: tell the user before launch and suggest connecting it. Replies that land in a CC'd colleague's mailbox are only seen if that mailbox is connected too.
- Pace is human: a few emails per minute per mailbox, within the sending window, up to each mailbox's daily cap. Never suggest blasting a list at once; bursts of identical mail get flagged by spam filters and company IT.

## Reading results

- Report the funnel per person, not per event: Sent, Delivered, Opened (at most), Clicked, Replied, Bounced, Unsubscribed.
- **Open rate = people who opened / delivered. Click rate = people who clicked / delivered.** Never divide by sent when delivered is known.
- Opens are inflated: Apple Mail and company scanners load the tracking image without a person reading. Report opens as "at most N" and treat clicks and replies as the real signal. An open within seconds of delivery is almost always a machine.
- "Delivered" does not mean inbox; spam-folder landings are not reported by anyone. Replies and the user's own test inbox are the truth.
- A bounce is permanent for that address. A "deferred" email is still being retried by the receiving server and is not a failure.
- Zero opens on emails sent with tracking off means no data, not no opens.
- When numbers look wrong (open rate over 100%, replies higher than delivered), say so and explain the likely cause instead of reporting them.

## When something fails

- 401 or a refused key: the key was revoked or mistyped; ask the user to reconnect SendGrid. Do not retry.
- 403: the From address is not on an authenticated domain or verified sender; pick a sender on an authenticated domain.
- 429: SendGrid's rate limit; the campaign waits and retries on its own. Do not relaunch.
- An "uncertain" send (the provider did not answer) is never resent automatically, because the person may already have it. Tell the user.
- Bounces repeat: after a bounce, do not re-add that address to any campaign unless the user corrects it.
"##;

static INTENT: &str = "Campaign requests follow a fixed safe order (build, check, test to the user, \
     explicit go-ahead, launch), never BCC, keep the user's text, respect SendGrid's sender and \
     suppression rules, and report results per delivered email with opens treated as an upper bound.";

/// The skill's instructions as a composable prompt section.
pub static PROMPT: StaticPrompt<'static> = StaticPrompt::borrowed(TITLE, INSTRUCTIONS, INTENT);

/// The email-campaigns system skill.
pub static SKILL: SystemSkill = SystemSkill {
    slug: "email-campaigns",
    name: "Email Campaigns",
    content: &PROMPT,
};
