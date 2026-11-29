import { createAgent } from '@ui-sdk/web/agent'
import { askConfirm } from './confirm'

export const agent = createAgent({
  allow: (step) =>
    !step.confirm ||
    askConfirm({
      title: 'Agent action needs approval',
      body: [step.confirm],
      confirmLabel: 'Allow',
      agentConfirm: step.confirm,
      run: async () => {},
    }),
})
