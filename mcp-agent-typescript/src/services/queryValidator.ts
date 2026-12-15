// Turns untrusted LLM output into a query the server accepts.
//
// The model's answer is treated as data from an untrusted source: anything that
// is not in the schema below is dropped, and every value is type-checked and
// bounded. This is what stops prompt injection in a user's question from
// turning into an unexpected request to the server.

export const TEXT_FILTER_FIELDS = ['name', 'department', 'role', 'status'] as const;
export const SORT_FIELDS = [
  'id',
  'name',
  'department',
  'role',
  'status',
  'project_hours',
  'join_date',
] as const;
export const MAX_LIMIT = 100;
export const DEFAULT_LIMIT = 20;
const MAX_OFFSET = 100_000;
const MAX_TEXT = 100;
const MAX_LIST = 20;

type TextFilterField = (typeof TEXT_FILTER_FIELDS)[number];
export type SortField = (typeof SORT_FIELDS)[number];

export interface StructuredQuery {
  filters?: Partial<Record<TextFilterField, string | string[]>>;
  ranges?: {
    project_hours?: { gt?: number; gte?: number; lt?: number; lte?: number };
    join_date?: { after?: string; before?: string; gte?: string; lte?: string };
  };
  search?: string;
  sort?: { field: SortField; order: 'asc' | 'desc' };
  limit: number;
  offset?: number;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

// eslint-disable-next-line no-control-regex
const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/g;

function cleanText(value: unknown): string | undefined {
  if (typeof value !== 'string') return undefined;
  const text = value.replace(CONTROL_CHARS, '').trim();
  if (!text) return undefined;
  return text.slice(0, MAX_TEXT);
}

function cleanTextOrList(value: unknown): string | string[] | undefined {
  if (Array.isArray(value)) {
    const items = value.map(cleanText).filter((v): v is string => v !== undefined);
    const unique = [...new Set(items)].slice(0, MAX_LIST);
    if (unique.length === 0) return undefined;
    return unique.length === 1 ? unique[0] : unique;
  }
  return cleanText(value);
}

function cleanNumber(value: unknown): number | undefined {
  const n = typeof value === 'string' && value.trim() !== '' ? Number(value) : value;
  if (typeof n !== 'number' || !Number.isFinite(n)) return undefined;
  if (Math.abs(n) > 1_000_000) return undefined;
  return n;
}

const ISO_DATE = /^\d{4}-\d{2}-\d{2}$/;

function cleanDate(value: unknown): string | undefined {
  if (typeof value !== 'string' || !ISO_DATE.test(value)) return undefined;
  const parsed = new Date(`${value}T00:00:00Z`);
  if (Number.isNaN(parsed.getTime()) || parsed.toISOString().slice(0, 10) !== value) {
    return undefined;
  }
  return value;
}

function cleanInt(value: unknown, min: number, max: number): number | undefined {
  const n = cleanNumber(value);
  if (n === undefined) return undefined;
  return Math.min(max, Math.max(min, Math.trunc(n)));
}

/** Validate and normalise a parsed LLM answer. Never throws on bad shapes. */
export function sanitizeQuery(raw: unknown): StructuredQuery {
  const input = isRecord(raw) ? raw : {};
  const query: StructuredQuery = { limit: DEFAULT_LIMIT };

  if (isRecord(input.filters)) {
    const filters: StructuredQuery['filters'] = {};
    for (const field of TEXT_FILTER_FIELDS) {
      const value = cleanTextOrList(input.filters[field]);
      if (value !== undefined) filters[field] = value;
    }
    if (Object.keys(filters).length > 0) query.filters = filters;
  }

  if (isRecord(input.ranges)) {
    const ranges: NonNullable<StructuredQuery['ranges']> = {};
    const ph = input.ranges.project_hours;
    if (isRecord(ph)) {
      const out: NonNullable<typeof ranges.project_hours> = {};
      for (const op of ['gt', 'gte', 'lt', 'lte'] as const) {
        const n = cleanNumber(ph[op]);
        if (n !== undefined) out[op] = n;
      }
      if (Object.keys(out).length > 0) ranges.project_hours = out;
    }
    const jd = input.ranges.join_date;
    if (isRecord(jd)) {
      const out: NonNullable<typeof ranges.join_date> = {};
      for (const op of ['after', 'before', 'gte', 'lte'] as const) {
        const d = cleanDate(jd[op]);
        if (d !== undefined) out[op] = d;
      }
      if (Object.keys(out).length > 0) ranges.join_date = out;
    }
    if (Object.keys(ranges).length > 0) query.ranges = ranges;
  }

  const search = cleanText(input.search);
  if (search) query.search = search;

  if (isRecord(input.sort)) {
    const field = input.sort.field;
    if (typeof field === 'string' && (SORT_FIELDS as readonly string[]).includes(field)) {
      query.sort = {
        field: field as SortField,
        order: input.sort.order === 'desc' ? 'desc' : 'asc',
      };
    }
  }

  query.limit = cleanInt(input.limit, 1, MAX_LIMIT) ?? DEFAULT_LIMIT;
  const offset = cleanInt(input.offset, 0, MAX_OFFSET);
  if (offset) query.offset = offset;

  return query;
}

/** Pull the first JSON object out of a model reply (it may add prose or code fences). */
export function extractJson(content: string): unknown {
  const fenced = content.match(/```(?:json)?\s*([\s\S]*?)```/i);
  const text = fenced?.[1] ?? content;
  const start = text.indexOf('{');
  const end = text.lastIndexOf('}');
  if (start === -1 || end <= start) {
    throw new Error('The model did not return a JSON object');
  }
  return JSON.parse(text.slice(start, end + 1));
}

/** Strip characters that could inject terminal escape sequences into output. */
export function safeForTerminal(value: unknown): string {
  const text = typeof value === 'string' ? value : JSON.stringify(value) ?? '';
  return text.replace(CONTROL_CHARS, '');
}

const MAX_QUESTION_LENGTH = 500;

/** Bound and clean the user's question before it goes into the prompt. */
export function cleanQuestion(question: string): string {
  return question.replace(CONTROL_CHARS, ' ').trim().slice(0, MAX_QUESTION_LENGTH);
}
