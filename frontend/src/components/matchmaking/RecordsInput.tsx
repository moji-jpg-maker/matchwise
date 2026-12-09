'use client';

import { fieldLabel, optionLabel } from '@/lib/field-label';
import React from 'react';
import { Plus, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { FieldDef, RecordValue, Value, kindName, kindOptions } from '@/types/matchmaking';
import { useI18n } from '@/i18n';

interface Props {
  defs: FieldDef[];
  entries: RecordValue[];
  entryLabel: string;
  addLabel: string;
  onChange: (next: RecordValue[] | null) => void;
}

/** Editor for a repeating group of sub-fields, e.g. one card per child. */
export function RecordsInput({ defs, entries, entryLabel, addLabel, onChange }: Props) {
  const { t, fmt, locale } = useI18n();
  const emit = (next: RecordValue[]) => onChange(next.length ? next : null);

  const setSub = (i: number, key: string, v: Value | null) => {
    const next = entries.map((e, j) => {
      if (j !== i) return e;
      const copy: RecordValue = { ...e };
      if (v === null) delete copy[key];
      else copy[key] = v;
      return copy;
    });
    emit(next);
  };

  return (
    <div className="space-y-3">
      {entries.map((entry, i) => (
        <div key={i} className="border rounded-md p-3 bg-gray-50 space-y-2">
          <div className="flex items-center justify-between">
            <span className="text-sm font-medium">
              {t('profile.entryNumbered', { entry: entryLabel, number: fmt.number(i + 1) })}
            </span>
            <button
              type="button"
              className="p-1 rounded hover:bg-gray-200"
              aria-label={t('profile.removeEntry', { entry: entryLabel, number: fmt.number(i + 1) })}
              onClick={() => emit(entries.filter((_, j) => j !== i))}
            >
              <X className="w-4 h-4" />
            </button>
          </div>
          <div className="grid grid-cols-2 gap-3">
            {defs.map((d) => {
              const kind = kindName(d.kind);
              const v = entry[d.key];
              return (
                <label key={d.key} className="text-xs text-gray-600 space-y-1 block">
                  <span>
                    {fieldLabel(d, locale)}
                    {d.required && <span className="text-red-500"> *</span>}
                  </span>
                  {kind === 'number' && (
                    <Input
                      type="number"
                      dir="ltr"
                      value={typeof v === 'number' ? String(v) : ''}
                      onChange={(e) => setSub(i, d.key, e.target.value === '' ? null : Number(e.target.value))}
                    />
                  )}
                  {kind === 'text' && (
                    <div className="space-y-1">
                      <Input
                        value={typeof v === 'string' ? v : ''}
                        onChange={(e) => setSub(i, d.key, e.target.value === '' ? null : e.target.value)}
                      />
                      <button
                        type="button"
                        className="text-[11px] text-blue-600 hover:underline"
                        onClick={() => setSub(i, d.key, t('profile.notApplicableValue'))}
                      >
                        {t('profile.notApplicableHint')}
                      </button>
                    </div>
                  )}
                  {kind === 'bool' && (
                    <select
                      className="border rounded-md px-2 py-2 text-sm bg-white w-full"
                      value={typeof v === 'boolean' ? String(v) : ''}
                      onChange={(e) => setSub(i, d.key, e.target.value === '' ? null : e.target.value === 'true')}
                    >
                      <option value="">{t('profile.notSet')}</option>
                      <option value="true">{t('profiles.yes')}</option>
                      <option value="false">{t('profiles.no')}</option>
                    </select>
                  )}
                  {kind === 'choice' && (
                    <select
                      className="border rounded-md px-2 py-2 text-sm bg-white w-full"
                      value={typeof v === 'string' ? v : ''}
                      onChange={(e) => setSub(i, d.key, e.target.value === '' ? null : e.target.value)}
                    >
                      <option value="">{t('profile.notSet')}</option>
                      {kindOptions(d.kind).map((o) => (
                        <option key={o} value={o}>{optionLabel(d, o, locale)}</option>
                      ))}
                    </select>
                  )}
                </label>
              );
            })}
          </div>
        </div>
      ))}
      <Button type="button" variant="outline" size="sm" onClick={() => emit([...entries, {}])}>
        <Plus className="w-4 h-4 me-1" /> {addLabel}
      </Button>
    </div>
  );
}
