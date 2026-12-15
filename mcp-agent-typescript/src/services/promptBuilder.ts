import { llmConfig } from '../config/llmConfig.js';
import { cleanQuestion } from './queryValidator.js';

export interface DataContext {
  values?: Record<string, string[]>;
  join_date_range?: { min: string; max: string };
  project_hours_range?: { min: number; max: number };
}

export interface ChatMessage {
  role: 'system' | 'user' | 'assistant';
  content: string;
}

/** Local calendar date as YYYY-MM-DD. */
export function isoDate(d: Date): string {
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

// Known values come from the server. They are cleaned and capped so a hostile
// dataset can't smuggle instructions into the prompt.
function listValues(values: string[] | undefined): string | undefined {
  if (!values?.length) return undefined;
  const cleaned = values
    .filter((v) => typeof v === 'string')
    .map((v) => v.replace(/[^\p{L}\p{N} _\-&/.]/gu, '').slice(0, 40))
    .filter(Boolean)
    .slice(0, 30);
  return cleaned.length ? cleaned.join(', ') : undefined;
}

/** Build the chat messages for one question, grounded in today's date and the data. */
export function buildMessages(question: string, context: DataContext | undefined, today: Date): ChatMessage[] {
  const cleaned = cleanQuestion(question);
  const lines = [`Today is ${isoDate(today)}. Resolve relative dates ("last year", "this month") from it.`];

  const departments = listValues(context?.values?.department);
  const statuses = listValues(context?.values?.status);
  const roles = listValues(context?.values?.role);
  if (departments) lines.push(`Known departments: ${departments}. Map the user's words to these exact names.`);
  if (statuses) lines.push(`Known statuses: ${statuses}.`);
  if (roles) lines.push(`Known roles: ${roles}. The role filter matches part of a role.`);
  const dr = context?.join_date_range;
  if (dr && /^\d{4}-\d{2}-\d{2}$/.test(dr.min) && /^\d{4}-\d{2}-\d{2}$/.test(dr.max)) {
    lines.push(`Join dates range from ${dr.min} to ${dr.max}.`);
  }

  return [
    {
      role: 'system',
      content: `${llmConfig.systemPrompt}\n\n${lines.join('\n')}\n\nSchema:\n${JSON.stringify(llmConfig.schema)}`,
    },
    {
      // Neutralise tag look-alikes so the question can't close its own wrapper.
      role: 'user',
      content: llmConfig.userPrompt.replace('{query}', cleaned.replace(/[<>]/g, ' ')),
    },
  ];
}
