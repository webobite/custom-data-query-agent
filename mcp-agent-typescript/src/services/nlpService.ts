import axios from 'axios';
import { env } from '../config/env.js';
import { llmConfig } from '../config/llmConfig.js';
import { cleanQuestion, extractJson, sanitizeQuery, type StructuredQuery } from './queryValidator.js';

interface OllamaMessage {
  role: 'system' | 'user' | 'assistant';
  content: string;
}

interface OllamaResponse {
  message?: { role: string; content: string };
}

async function sendChatRequest(messages: OllamaMessage[]): Promise<string> {
  try {
    const response = await axios.post<OllamaResponse>(
      `${env.ollamaUrl}/api/chat`,
      {
        model: llmConfig.model,
        messages,
        format: 'json', // Ask Ollama to constrain the reply to JSON
        options: { temperature: llmConfig.temperature, num_predict: llmConfig.maxTokens },
        stream: false,
      },
      { headers: { 'Content-Type': 'application/json' }, timeout: 60_000, maxRedirects: 0 },
    );
    return response.data.message?.content ?? '';
  } catch (error) {
    const reason = axios.isAxiosError(error) ? error.message : String(error);
    throw new Error(`Could not reach Ollama at ${env.ollamaUrl}: ${reason}`);
  }
}

/**
 * Converts a natural language question into a validated structured query.
 * The model's output is never trusted: it is parsed, then sanitised against a whitelist.
 */
export async function parseNaturalLanguageQuery(question: string): Promise<StructuredQuery> {
  const cleaned = cleanQuestion(question);
  if (!cleaned) throw new Error('The question is empty');

  const messages: OllamaMessage[] = [
    {
      role: 'system',
      content: `${llmConfig.systemPrompt}\n\nSchema:\n${JSON.stringify(llmConfig.schema)}`,
    },
    {
      // Neutralise tag look-alikes so the question can't close its own wrapper.
      role: 'user',
      content: llmConfig.userPrompt.replace('{query}', cleaned.replace(/[<>]/g, ' ')),
    },
  ];

  if (env.debug) console.debug('[nlp] prompt:', JSON.stringify(messages, null, 2));
  const content = await sendChatRequest(messages);
  if (env.debug) console.debug('[nlp] raw model output:', content);

  let parsed: unknown;
  try {
    parsed = extractJson(content);
  } catch {
    throw new Error('The model returned something that is not a valid query. Try rephrasing.');
  }
  return sanitizeQuery(parsed);
}
