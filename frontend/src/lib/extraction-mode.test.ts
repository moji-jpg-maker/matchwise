import { describe, expect, test } from 'bun:test';
import type { MessageKey } from '@/i18n/types';
import {
  DEFAULT_EXTRACTION_MODE,
  EXTRACTION_MODES,
  llmStatusKey,
  modeDescriptionKey,
  modeLabelKey,
  modeRunKey,
  statusLine,
  statusParts,
} from './extraction-mode';

const TEMPLATES: Partial<Record<MessageKey, string>> = {
  'aiPanel.rulesNone': 'rules-none {ms}',
  'aiPanel.rulesOne': 'rules-one {ms}',
  'aiPanel.rulesMany': 'rules-many {count} {ms}',
  'aiPanel.aiReadOne': 'ai-one {seconds}',
  'aiPanel.aiReadMany': 'ai-many {count} {seconds}',
  'aiPanel.aiNothingLeft': 'nothing-left',
  'aiPanel.aiUnavailable': 'unavailable {reason}',
  'aiPanel.aiFailed': 'failed {reason}',
  'aiPanel.aiDisabled': 'disabled',
  'aiPanel.statusSeparator': ' | ',
};

const t = (key: MessageKey, params?: Record<string, string | number>): string => {
  const template = TEMPLATES[key] ?? key;
  return template.replace(/\{(\w+)\}/g, (match, name) => (params && name in params ? String(params[name]) : match));
};

const fmt = { number: (value: number) => String(value) };

describe('extraction mode labels', () => {
  test('defaults to rules_ai and lists the modes in order', () => {
    expect(DEFAULT_EXTRACTION_MODE).toBe('rules_ai');
    expect(EXTRACTION_MODES).toEqual(['rules_ai', 'ai_only', 'rules_only']);
  });

  test('each mode has its own label, description and run label', () => {
    expect(modeLabelKey('rules_ai')).toBe('extraction.modeRulesAi');
    expect(modeLabelKey('ai_only')).toBe('extraction.modeAiOnly');
    expect(modeLabelKey('rules_only')).toBe('extraction.modeRulesOnly');
    expect(modeDescriptionKey('ai_only')).toBe('extraction.descAiOnly');
    expect(modeRunKey('rules_only')).toBe('extraction.runRulesOnly');
  });
});

describe('status line', () => {
  const base = { rule_count: 0, ai_count: 0, llm_status: 'ok' as const, llm_error: null, timings: { rules_ms: 0, llm_ms: 0 } };

  test('rules + AI shows both tiers', () => {
    const parts = statusParts({ ...base, mode: 'rules_ai', rule_count: 2, ai_count: 1, timings: { rules_ms: 1200, llm_ms: 1200 } }, t, fmt);
    expect(parts).toEqual(['rules-many 2 1200', 'ai-one 1.2']);
  });

  test('AI only omits the rule tier', () => {
    const parts = statusParts({ ...base, mode: 'ai_only', ai_count: 2, timings: { rules_ms: 0, llm_ms: 2500 } }, t, fmt);
    expect(parts).toEqual(['ai-many 2 2.5']);
  });

  test('rules only shows the rule count and the disabled marker', () => {
    const parts = statusParts({ ...base, mode: 'rules_only', rule_count: 1, llm_status: 'disabled', timings: { rules_ms: 5, llm_ms: 0 } }, t, fmt);
    expect(parts).toEqual(['rules-one 5', 'disabled']);
  });

  test('failure carries the reason and joins with the separator', () => {
    const view = { ...base, mode: 'ai_only' as const, llm_status: 'failed' as const, llm_error: 'timeout', timings: { rules_ms: 0, llm_ms: 800 } };
    expect(statusParts(view, t, fmt)).toEqual(['failed timeout']);
    expect(statusLine(view, t, fmt)).toBe('failed timeout');
  });
});

describe('entry status keys', () => {
  test('maps each known status and ignores the rest', () => {
    expect(llmStatusKey('running')).toBe('intake.llmStatus.running');
    expect(llmStatusKey('disabled')).toBe('intake.llmStatus.disabled');
    expect(llmStatusKey('failed')).toBe('intake.llmStatus.failed');
    expect(llmStatusKey(null)).toBeNull();
    expect(llmStatusKey('something-else')).toBeNull();
  });
});
