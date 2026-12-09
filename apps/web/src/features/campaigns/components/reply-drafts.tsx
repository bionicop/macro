import { toast } from '@core/component/Toast/Toast';
import PaperPlaneTiltIcon from '@icon/system/regular/paper-plane-tilt.svg';
import { Button, cn } from '@ui';
import { createSignal, For, Show } from 'solid-js';
import {
  type CampaignReplyDraft,
  useCampaignReplyDraftsQuery,
  useSendReplyDraft,
  useUpdateReplyDraft,
} from '../queries';
import { Card } from './card';

const sentAt = (iso: string) =>
  new Date(iso).toLocaleString(undefined, {
    day: 'numeric',
    month: 'short',
    hour: 'numeric',
    minute: '2-digit',
  });

/**
 * Answers drafted for people who replied, each waiting for a person to read,
 * edit and send or dismiss. Nothing goes out without a click on Send.
 */
export function ReplyDrafts(props: { campaignId: string }) {
  const drafts = useCampaignReplyDraftsQuery(() => props.campaignId);
  const open = () =>
    (drafts.data ?? []).filter(
      (draft) => draft.status === 'pending' || draft.status === 'ready'
    );
  return (
    <Show when={open().length}>
      <Card
        title="Replies to answer"
        description="Drafted in your voice. Read, edit, then send or dismiss."
      >
        <ul class="flex flex-col pb-2">
          <For each={open()}>
            {(draft) => (
              <DraftRow campaignId={props.campaignId} draft={draft} />
            )}
          </For>
        </ul>
      </Card>
    </Show>
  );
}

function DraftRow(props: { campaignId: string; draft: CampaignReplyDraft }) {
  const update = useUpdateReplyDraft();
  const send = useSendReplyDraft();
  const [expanded, setExpanded] = createSignal(false);
  const [subject, setSubject] = createSignal(props.draft.subject);
  const [body, setBody] = createSignal(props.draft.body);
  const [confirming, setConfirming] = createSignal(false);

  const drafting = () => props.draft.status === 'pending' && !body().trim();
  const changed = () =>
    subject() !== props.draft.subject || body() !== props.draft.body;
  const busy = () => update.isPending || send.isPending;
  const who = () => props.draft.name || props.draft.email;

  const save = () =>
    update.mutateAsync({
      id: props.campaignId,
      draftId: props.draft.id,
      patch: { subject: subject(), body: body() },
    });

  const onSave = async () => {
    try {
      await save();
      toast.success('Draft saved');
    } catch {
      toast.failure('Couldn’t save the draft. Try again.');
    }
  };

  const onDismiss = async () => {
    try {
      await update.mutateAsync({
        id: props.campaignId,
        draftId: props.draft.id,
        patch: { status: 'dismissed' },
      });
      toast.success(`Dismissed the reply to ${who()}`);
    } catch {
      toast.failure('Couldn’t dismiss the draft. Try again.');
    }
  };

  const onSend = async () => {
    if (!confirming()) {
      setConfirming(true);
      return;
    }
    setConfirming(false);
    try {
      if (changed()) await save();
    } catch {
      toast.failure('Couldn’t save the draft, so it was not sent.');
      return;
    }
    try {
      await send.mutateAsync({
        id: props.campaignId,
        draftId: props.draft.id,
      });
      toast.success(`Sent your reply to ${who()}`);
    } catch {
      toast.failure('Couldn’t send the reply. It is still here to try again.');
    }
  };

  return (
    <li class="border-b border-edge-muted/60 last:border-b-0">
      <button
        type="button"
        aria-expanded={expanded()}
        onClick={() => setExpanded(!expanded())}
        class="flex w-full min-w-0 items-center gap-3 px-4 py-2.5 text-left not-touch:hover:bg-hover"
      >
        <span class="flex min-w-0 flex-1 flex-col">
          <span class="ph-no-capture truncate text-sm font-medium">
            {who()}
          </span>
          <span class="truncate text-xs text-ink-muted">
            {props.draft.subject || 'No subject'}
          </span>
        </span>
        <span
          class={cn(
            'shrink-0 rounded px-1.5 text-xs',
            drafting() ? 'bg-hover text-ink-muted' : 'bg-accent/15 text-accent'
          )}
        >
          {drafting() ? 'Drafting…' : 'Ready'}
        </span>
        <span class="shrink-0 text-xs text-ink-extra-muted tabular-nums">
          {sentAt(props.draft.createdAt)}
        </span>
      </button>

      <Show when={expanded()}>
        <div class="flex flex-col gap-2 px-4 pt-1 pb-3">
          <Show when={props.draft.name}>
            <span class="ph-no-capture text-xs text-ink-muted">
              To {props.draft.email}
            </span>
          </Show>
          <input
            type="text"
            aria-label={`Subject of the reply to ${who()}`}
            value={subject()}
            onInput={(event) => setSubject(event.currentTarget.value)}
            placeholder="Subject"
            class="w-full rounded-md border border-edge-muted bg-transparent px-2 py-1.5 text-sm outline-none focus:border-accent"
          />
          <textarea
            aria-label={`Reply to ${who()}`}
            value={body()}
            onInput={(event) => setBody(event.currentTarget.value)}
            placeholder={
              drafting()
                ? 'The draft is still being written. You can write it yourself.'
                : 'Write your reply'
            }
            class="ph-no-capture min-h-40 w-full resize-y rounded-md border border-edge-muted bg-transparent px-2 py-1.5 text-sm leading-relaxed outline-none focus:border-accent"
          />
          <div class="flex items-center justify-end gap-2">
            <Button
              variant="ghost"
              size="sm"
              disabled={busy()}
              onClick={() => void onDismiss()}
            >
              Dismiss
            </Button>
            <Button
              variant="ghost"
              size="sm"
              disabled={busy() || !changed()}
              onClick={() => void onSave()}
            >
              Save
            </Button>
            <Button
              size="sm"
              disabled={busy() || !body().trim()}
              onClick={() => void onSend()}
              onBlur={() => setConfirming(false)}
            >
              <PaperPlaneTiltIcon class="size-3.5" />
              {confirming() ? `Send to ${who()}?` : 'Send'}
            </Button>
          </div>
        </div>
      </Show>
    </li>
  );
}
