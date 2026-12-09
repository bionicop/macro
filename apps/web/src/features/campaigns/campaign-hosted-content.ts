import { paneRoute } from '@app/routes/app-route';
import type { SplitContent } from '@components/app/split-layout/layoutManager';

/** Opens one campaign's overview in the Campaigns view, with a durable route. */
export function campaignHostedContent(campaignId: string): SplitContent {
  return {
    type: 'component',
    id: 'campaigns',
    entryMetadata: {
      route: paneRoute(
        { id: 'view-campaigns', params: {} },
        {
          id: 'campaigns-campaign',
          params: { campaignId, section: 'overview' },
        }
      ),
    },
  };
}
