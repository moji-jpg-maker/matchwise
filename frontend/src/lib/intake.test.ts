import { describe, expect, test } from 'bun:test';
import type { ExtractionPreset, ExtractionPresetField } from '@/types/matchmaking';
import { allowedFieldKeys, bulkFieldPlan, countEntries, splitCorpusBlocks } from './intake';

const field = (key: string, sensitive = false): ExtractionPresetField => ({ key, label: key, sensitive });

const preset = (fields: string[], withPreferences = false): ExtractionPreset => ({
  id: 'p1',
  name: 'Preset',
  fields,
  with_preferences: withPreferences,
  is_default: false,
});

describe('countEntries', () => {
  test('JSON entries count only non-blank strings', () => {
    expect(countEntries('', ['Sara', '   ', 'Reza'])).toBe(2);
    expect(countEntries('', [])).toBe(0);
  });

  test('leading and trailing separators add no entries', () => {
    expect(countEntries('---\nSara: nurse\n---\nReza: teacher\n---', null)).toBe(2);
  });

  test('consecutive separators add no entries', () => {
    expect(countEntries('Sara: nurse\n---\n---\n---\nReza: teacher', null)).toBe(2);
  });

  test('a separator-only corpus has no entries', () => {
    expect(countEntries('---\n---\n  ---  ', null)).toBe(0);
  });

  test('CRLF corpora split the same way', () => {
    expect(countEntries('---\r\nSara\r\n---\r\nReza\r\n---', null)).toBe(2);
    expect(splitCorpusBlocks('---\r\nSara\r\n---\r\nReza\r\n---')).toEqual(['Sara', 'Reza']);
  });

  test('blank lines split when no separator is present', () => {
    expect(countEntries('Sara\n\n\nReza\n\n', null)).toBe(2);
  });
});

describe('bulkFieldPlan', () => {
  const eligible = [field('age'), field('city'), field('health', true)];

  test('no preset reads every eligible field', () => {
    expect(bulkFieldPlan(null, eligible)).toEqual({
      fields: ['age', 'city', 'health'],
      withPreferences: false,
      missing: [],
      status: 'none',
    });
  });

  test('a preset narrows the list and carries its preferences flag', () => {
    expect(bulkFieldPlan(preset(['age', 'city'], true), eligible)).toEqual({
      fields: ['age', 'city'],
      withPreferences: true,
      missing: [],
      status: 'none',
    });
  });

  test('keys missing from this build are reported, not silently dropped', () => {
    expect(bulkFieldPlan(preset(['age', 'removed']), eligible)).toEqual({
      fields: ['age'],
      withPreferences: false,
      missing: ['removed'],
      status: 'missing_fields',
    });
  });

  test('a preset with no usable fields falls back to every eligible field', () => {
    expect(bulkFieldPlan(preset(['removed', 'also_removed'], true), eligible)).toEqual({
      fields: ['age', 'city', 'health'],
      withPreferences: true,
      missing: ['removed', 'also_removed'],
      status: 'missing_fields',
    });
  });

  test('an empty preset reads every eligible field', () => {
    expect(bulkFieldPlan(preset([]), eligible).fields).toEqual(['age', 'city', 'health']);
  });

  test('no eligible fields is reported as no_fields', () => {
    expect(bulkFieldPlan(null, []).status).toBe('no_fields');
    expect(bulkFieldPlan(preset(['age']), []).status).toBe('no_fields');
  });
});

describe('allowedFieldKeys', () => {
  test('sensitive fields are included only when consent allows them', () => {
    const fields = [field('age'), field('health', true)];
    expect(allowedFieldKeys(fields, false)).toEqual(['age']);
    expect(allowedFieldKeys(fields, true)).toEqual(['age', 'health']);
  });
});
