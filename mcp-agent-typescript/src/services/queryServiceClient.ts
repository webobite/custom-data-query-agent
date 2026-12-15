import axios, { isAxiosError } from 'axios';
import { env } from '../config/env.js';
import type { StructuredQuery } from './queryValidator.js';
import type { DataContext } from './promptBuilder.js';

export interface DataRecord {
  id: number;
  name: string;
  department: string;
  role?: string;
  project_hours: number;
  join_date?: string;
  status?: string;
  [key: string]: unknown;
}

export interface QueryMetadata {
  total_matches?: number;
  returned?: number;
  limit?: number;
  offset?: number;
  has_more?: boolean;
  [key: string]: unknown;
}

export interface ErrorResponse {
  error: string;
  details?: unknown;
  code?: string | number;
}

export type QueryResult =
  | { success: true; data: DataRecord[]; metadata?: QueryMetadata }
  | { success: false; error: ErrorResponse };

interface SuccessBody {
  data?: DataRecord[];
  metadata?: QueryMetadata;
}

function authHeaders(): Record<string, string> {
  return env.queryApiKey ? { 'X-API-Key': env.queryApiKey } : {};
}

/** Fetch column names and known values. Returns undefined if the server can't provide them. */
export async function fetchDataContext(): Promise<DataContext | undefined> {
  try {
    const response = await axios.get<DataContext>(`${env.queryServerUrl}/schema`, {
      headers: { Accept: 'application/json', ...authHeaders() },
      timeout: 10_000,
      maxRedirects: 0,
      maxContentLength: 1024 * 1024,
    });
    return typeof response.data === 'object' && response.data !== null ? response.data : undefined;
  } catch {
    return undefined;
  }
}

/** Sends an already-validated query to the server. */
export async function queryCustomData(query: StructuredQuery): Promise<QueryResult> {
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
    Accept: 'application/json',
  };
  Object.assign(headers, authHeaders());

  if (env.debug) console.debug('[client] request body:', JSON.stringify(query));

  try {
    const response = await axios.post<SuccessBody>(`${env.queryServerUrl}/query`, query, {
      headers,
      timeout: 30_000,
      // Don't follow redirects: they could send the API key to another host.
      maxRedirects: 0,
      maxContentLength: 5 * 1024 * 1024,
    });
    const data = Array.isArray(response.data?.data) ? response.data.data : [];
    return { success: true, data, metadata: response.data?.metadata };
  } catch (error) {
    if (isAxiosError(error)) {
      const status = error.response?.status;
      const body = error.response?.data as Record<string, unknown> | undefined;
      let message = 'The query server returned an error';
      if (status === 401) message = 'The query server rejected the API key (set QUERY_API_KEY)';
      else if (status === 422) message = 'The query server rejected the query as invalid';
      else if (status === 413) message = 'The query was too large';
      else if (!error.response) message = `Could not reach the query server at ${env.queryServerUrl}`;
      return {
        success: false,
        error: { error: message, details: body?.detail ?? body?.error, code: status },
      };
    }
    return {
      success: false,
      error: { error: 'Unexpected error', details: error instanceof Error ? error.message : String(error) },
    };
  }
}
