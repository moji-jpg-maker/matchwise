'use client';

import React from 'react';
import { useI18n } from '@/i18n';
import { EXTRACTION_MODES, modeDescriptionKey, modeLabelKey } from '@/lib/extraction-mode';
import type { ExtractionMode } from '@/types/matchmaking';

/** A labelled radio group choosing which tier reads the text: rules + AI, AI only, or rules only. */
export function ExtractionModeSelect({ value, onChange, disabled }: {
  value: ExtractionMode;
  onChange: (mode: ExtractionMode) => void;
  disabled?: boolean;
}) {
  const { t } = useI18n();
  return (
    <fieldset className="space-y-1" disabled={disabled}>
      <legend className="text-xs text-gray-500">{t('extraction.legend')}</legend>
      <div className="flex flex-col gap-1">
        {EXTRACTION_MODES.map((mode) => (
          <label key={mode} className="flex items-start gap-2 text-xs">
            <input
              type="radio"
              name="extraction-mode"
              className="mt-0.5"
              checked={value === mode}
              disabled={disabled}
              onChange={() => onChange(mode)}
            />
            <span>
              <span className="font-medium">{t(modeLabelKey(mode))}</span>
              <span className="block text-gray-500">{t(modeDescriptionKey(mode))}</span>
            </span>
          </label>
        ))}
      </div>
    </fieldset>
  );
}
