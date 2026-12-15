// Runtime settings, read from environment variables so nothing secret lives in code.

function readUrl(name: string, fallback: string): string {
  const raw = process.env[name]?.trim() || fallback;
  let url: URL;
  try {
    url = new URL(raw);
  } catch {
    throw new Error(`${name} is not a valid URL`);
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    throw new Error(`${name} must use http or https`);
  }
  if (url.username || url.password) {
    throw new Error(`${name} must not contain credentials; use QUERY_API_KEY instead`);
  }
  return url.toString().replace(/\/+$/, '');
}

export const env = {
  /** Base URL of the query server, for example https://your-service.onrender.com */
  queryServerUrl: readUrl('QUERY_SERVER_URL', 'http://localhost:8000'),
  /** Sent as X-API-Key when set. Must match the server's API_KEY. */
  queryApiKey: process.env.QUERY_API_KEY?.trim() || undefined,
  /** Base URL of the Ollama server. */
  ollamaUrl: readUrl('OLLAMA_URL', 'http://localhost:11434'),
  /** Ollama model name. */
  ollamaModel: process.env.OLLAMA_MODEL?.trim() || 'llama3',
  /** Print prompts, raw model output and request bodies. Off by default. */
  debug: process.env.DEBUG_QUERY_AGENT === '1' || process.env.NODE_ENV === 'development',
};

/** Warn when an API key would travel over plain HTTP to another machine. */
export function insecureTransportWarning(): string | undefined {
  const url = new URL(env.queryServerUrl);
  const local = ['localhost', '127.0.0.1', '::1', '[::1]'].includes(url.hostname);
  if (env.queryApiKey && url.protocol === 'http:' && !local) {
    return 'QUERY_SERVER_URL uses http, so the API key is sent unencrypted. Use https.';
  }
  return undefined;
}
