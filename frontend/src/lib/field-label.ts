import type { FieldDef } from '@/types/matchmaking';
import type { Locale } from '@/i18n/types';

export function fieldLabel(def: Pick<FieldDef, 'label' | 'label_fa'>, locale: Locale): string {
  const persian = def.label_fa?.trim();
  return locale === 'fa' && persian ? persian : def.label;
}

/** Labels for completion issues that are not registry fields (for example the required photo). */
const SYNTHETIC_LABELS: Record<string, Record<Locale, string>> = {
  photos: { en: 'Photos', fa: 'عکس‌ها' },
};

export function syntheticFieldLabel(key: string, locale: Locale): string | undefined {
  return SYNTHETIC_LABELS[key]?.[locale];
}

/** Human wording for one stored option key. Unlabeled options fall back to the key with underscores spaced. */
export function optionLabel(def: Pick<FieldDef, 'option_labels_fa'>, option: string, locale: Locale): string {
  const persian = locale === 'fa' ? def.option_labels_fa?.[option]?.trim() : undefined;
  return persian || option.replace(/_/g, ' ');
}
