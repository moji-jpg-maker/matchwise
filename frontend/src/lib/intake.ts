import type { ExtractionPreset, ExtractionPresetField } from '@/types/matchmaking';

/** A separator line is dashes only, trimmed, at least three of them — the same rule the backend applies. */
export const isSeparatorLine = (line: string): boolean => {
  const trimmed = line.trim();
  return trimmed.length >= 3 && /^-+$/.test(trimmed);
};

/**
 * The blocks a corpus will become, matching `matchmaking_core::intake::split_corpus`: a separator line starts a
 * new block, blank lines are the fallback when no separator exists, and a block with only whitespace never counts.
 */
export const splitCorpusBlocks = (corpus: string): string[] => {
  const lines = corpus.replace(/\r\n/g, '\n').replace(/\r/g, '\n').split('\n');
  const chunks: string[] = [];

  if (lines.some(isSeparatorLine)) {
    let current: string[] = [];
    const push = () => {
      if (current.some((line) => line.trim() !== '')) chunks.push(current.join('\n'));
      current = [];
    };
    for (const line of lines) {
      if (isSeparatorLine(line)) push(); else current.push(line);
    }
    push();
    return chunks;
  }

  let current: string[] = [];
  for (const line of lines) {
    if (line.trim() === '') {
      if (current.length > 0) {
        chunks.push(current.join('\n'));
        current = [];
      }
    } else {
      current.push(line);
    }
  }
  if (current.length > 0) chunks.push(current.join('\n'));
  return chunks;
};

/** The number of entries a paste or file will produce. A `.json` array is already split; its blank strings are not entries. */
export const countEntries = (corpus: string, entries: string[] | null): number => {
  if (entries) return entries.filter((entry) => entry.trim() !== '').length;
  return splitCorpusBlocks(corpus).length;
};

export type BulkFieldStatus = 'none' | 'missing_fields' | 'no_fields';

export interface BulkFieldPlan {
  /** The explicit list sent to the backend: every eligible key without a preset, else the preset's available keys. */
  fields: string[];
  /** The preset's preferences flag. Toggling the checkbox may still override this at the call site. */
  withPreferences: boolean;
  /** Preset keys this build does not offer. Shown so a stored preset never loses fields silently. */
  missing: string[];
  status: BulkFieldStatus;
}

/**
 * Which fields a bulk run asks for. Without a preset every eligible field is read; a preset narrows that list but
 * still reports keys it names that are not eligible here. An empty or fully unavailable preset falls back to every
 * eligible field, mirroring the backend's "empty preset reads everything" rule.
 */
export const bulkFieldPlan = (
  preset: ExtractionPreset | null,
  eligible: ExtractionPresetField[],
): BulkFieldPlan => {
  const all = eligible.map((field) => field.key);
  const eligibleKeys = new Set(all);
  if (!preset) {
    return { fields: all, withPreferences: false, missing: [], status: all.length === 0 ? 'no_fields' : 'none' };
  }

  const fields = preset.fields.filter((key) => eligibleKeys.has(key));
  const missing = preset.fields.filter((key) => !eligibleKeys.has(key));
  if (fields.length === 0) {
    return {
      fields: all,
      withPreferences: preset.with_preferences,
      missing,
      status: all.length === 0 ? 'no_fields' : missing.length > 0 ? 'missing_fields' : 'none',
    };
  }
  return {
    fields,
    withPreferences: preset.with_preferences,
    missing,
    status: missing.length > 0 ? 'missing_fields' : 'none',
  };
};

/** The four identity fields are never shared or sent to a model. */
export const NEVER_SHARED_KEYS = ['full_name', 'telegram_username', 'phone', 'telegram_phone'];

/**
 * Whether a field may be an extraction target. Records, Big Five scores and runtime questionnaire scores come from
 * structured instruments, never model inference; only the four identity fields are hard-blocked. `sensitive` no
 * longer gates AI, so it is ignored here beyond the runtime score fields it still marks.
 */
export const isExtractionField = (field: ExtractionPresetField): boolean =>
  !NEVER_SHARED_KEYS.includes(field.key) && !field.key.startsWith('big5_') && !field.sensitive;

/** The fields a one-by-one run may offer: every eligible key the provider/consent gate allows. */
export const allowedFieldKeys = (fields: ExtractionPresetField[], _includeSensitive: boolean): string[] =>
  fields.filter(isExtractionField).map((field) => field.key);
