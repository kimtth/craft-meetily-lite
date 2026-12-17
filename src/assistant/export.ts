import type { Meeting } from '../types';
import { citationParts, citationSegment, citationTimestamp, sortedCitationIds } from './Citations';
import type { CitationProps } from './Citations';

type ChatMessage = {
  role: 'user' | 'assistant';
  text: string;
  sourceIds: string[];
  contextSegmentCount?: number;
  contextThroughSeconds?: number;
};

// Escape only what can start Markdown/HTML syntax, so the raw file stays
// readable: inline markers anywhere, block markers at line start, entities.
function markdownText(value: string): string {
  return value.replace(/\r\n?/g, '\n').split('\n').map(line => line
    .replace(/[\\`*_[\]<>|~]/g, '\\$&')
    .replace(/&(?=#?\w+;)/g, '\\&')
    .replace(/^(\s*)([#>+=-])/, '$1\\$2')
    .replace(/^(\s*\d+)([.)])/, '$1\\$2'))
    .join('  \n');
}

function referenceLabel(id: string, sources: CitationProps['sources'], stale: boolean) {
  const segment = !stale ? citationSegment(id, sources) : null;
  return segment ? citationTimestamp(segment.offsetSeconds) : 'Reference unavailable';
}

export function messagePlainText(message: ChatMessage, sources: CitationProps['sources'], stale: boolean): string {
  return message.role === 'user' ? message.text : citationParts(message.text, message.sourceIds)
    .map(part => part.kind === 'text' ? part.text
      : part.kind === 'unresolved' ? '[Reference unavailable]'
        : `[${sortedCitationIds(part.ids, sources).map(id => referenceLabel(id, sources, stale)).join(', ')}]`).join('');
}

export function assistantChatMarkdown(
  meeting: Pick<Meeting, 'title' | 'createdAt'>,
  messages: readonly ChatMessage[],
  sources: CitationProps['sources'],
  stale: boolean,
): string {
  const lines = [
    `# ${markdownText(meeting.title || 'Untitled meeting')}`,
    '',
    'Meeting Assistant chat',
    '',
    `Meeting created: ${markdownText(meeting.createdAt)}`,
    '',
    'Only saved messages are included. Drafts and pending answers are not exported.',
    '',
  ];
  if (stale) {
    lines.push('> The transcript has changed or its saved version cannot be verified. References are unavailable.', '');
  }
  for (const [index, message] of messages.entries()) {
    lines.push(`## ${index + 1}. ${message.role === 'user' ? 'You' : 'Assistant'}`, '');
    lines.push(markdownText(messagePlainText(message, sources, stale)), '');
    if (message.role === 'assistant') {
      const { contextSegmentCount: count, contextThroughSeconds: through } = message;
      if (count != null && Number.isSafeInteger(count) && count >= 0
        && through != null && Number.isFinite(through) && through >= 0) {
        lines.push(`Transcript through ${citationTimestamp(through)} (${count} segments).`, '');
      }
      if (message.sourceIds.length) {
        const times = [...new Set(sortedCitationIds(message.sourceIds, sources).map(id => referenceLabel(id, sources, stale)))];
        lines.push(`Sources for this saved answer: ${times.join(', ')}.`, '');
      }
    }
  }
  return lines.join('\n');
}
