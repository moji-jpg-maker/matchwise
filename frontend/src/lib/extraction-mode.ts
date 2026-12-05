import type { MessageKey } from '@/i18n/types';
import type { Translate } from '@/lib/rules';
import type { AiExtraction, ExtractionMode } from '@/types/matchmaking';

/** The modes in the order the selector shows them; `rules_ai` is the default. */
export const EXTRACTION_MODES: ExtractionMode[] = ['rules_ai', 'ai_only', 'rules_only'];

export const DEFAULT_EXTRACTION_MODE: ExtractionMode = 'rules_ai';

export function modeLabelKey(mode: ExtractionMode): MessageKey {
  switch (mode) {
    case 'ai_only':
      return 'extraction.modeAiOnly';
    case 'rules_only':
      return 'extraction.modeRulesOnly';
    default:
      return 'extraction.modeRulesAi';
  }
}

export function modeDescriptionKey(mode: ExtractionMode): MessageKey {
  switch (mode) {
    case 'ai_only':
      return 'extraction.descAiOnly';
    case 'rules_only':
      return 'extraction.descRulesOnly';
    default:
      return 'extraction.descRulesAi';
  }
}

/** The run button's label, which changes with the tier the run will actually use. */
export function modeRunKey(mode: ExtractionMode): MessageKey {
  switch (mode) {
    case 'ai_only':
      return 'extraction.runAiOnly';
    case 'rules_only':
      return 'extraction.runRulesOnly';
    default:
      return 'extraction.runRulesAi';
  }
}

const seconds = (ms: number): string => (ms / 1000).toFixed(ms < 10000 ? 1 : 0);

/**
 * The "·"-joined line of what each tier did, so a partial run never looks like a silent failure. Pure so it can
 * be unit-tested without a renderer.
 */
export function statusParts(
  view: Pick<AiExtraction, 'mode' | 'rule_count' | 'ai_count' | 'llm_status' | 'llm_error' | 'timings'>,
  t: Translate,
  fmt: { number: (value: number) => string },
): string[] {
  const parts: string[] = [];
  const ms = fmt.number(view.timings.rules_ms);
  if (view.mode !== 'ai_only') {
    if (view.rule_count === 0) parts.push(t('aiPanel.rulesNone', { ms }));
    else if (view.rule_count === 1) parts.push(t('aiPanel.rulesOne', { ms }));
    else parts.push(t('aiPanel.rulesMany', { count: fmt.number(view.rule_count), ms }));
  }
  if (view.llm_status === 'ok') {
    parts.push(view.ai_count === 1
      ? t('aiPanel.aiReadOne', { seconds: seconds(view.timings.llm_ms) })
      : t('aiPanel.aiReadMany', { count: fmt.number(view.ai_count), seconds: seconds(view.timings.llm_ms) }));
  }
  if (view.llm_status === 'skipped_nothing_left') parts.push(t('aiPanel.aiNothingLeft'));
  if (view.llm_status === 'unavailable') parts.push(t('aiPanel.aiUnavailable', { reason: view.llm_error ?? '' }));
  if (view.llm_status === 'failed') parts.push(t('aiPanel.aiFailed', { reason: view.llm_error ?? '' }));
  if (view.llm_status === 'disabled') parts.push(t('aiPanel.aiDisabled'));
  return parts;
}

export function statusLine(
  view: Pick<AiExtraction, 'mode' | 'rule_count' | 'ai_count' | 'llm_status' | 'llm_error' | 'timings'>,
  t: Translate,
  fmt: { number: (value: number) => string },
): string {
  return statusParts(view, t, fmt).join(t('aiPanel.statusSeparator'));
}

/** A short, translated label for one entry's model-tier status, or null when it needs no label. */
export function llmStatusKey(status: string | null): MessageKey | null {
  switch (status) {
    case 'running':
      return 'intake.llmStatus.running';
    case 'ok':
      return 'intake.llmStatus.ok';
    case 'skipped_nothing_left':
      return 'intake.llmStatus.skipped';
    case 'unavailable':
      return 'intake.llmStatus.unavailable';
    case 'failed':
      return 'intake.llmStatus.failed';
    case 'disabled':
      return 'intake.llmStatus.disabled';
    default:
      return null;
  }
}
