// Wire ids of the upstream protocol legs (`Protocol` serde names). The same
// ids name inbound protocols, so one map labels the inbound endpoint badge
// and the protocol that actually served a request (issue #537).
export const endpointMeta: Record<string, { label: 'logEndpointChatFull' | 'logEndpointMessages' | 'logEndpointResponses' | 'logEndpointGemini'; color: string }> = {
  openai: { label: 'logEndpointChatFull', color: '#10a37f' },
  'openai-responses': { label: 'logEndpointResponses', color: '#0ea5e9' },
  anthropic: { label: 'logEndpointMessages', color: '#d7765a' },
  gemini: { label: 'logEndpointGemini', color: '#4285f4' },
}