'use client';

import { fieldLabel, optionLabel, syntheticFieldLabel } from '@/lib/field-label';
import React, { Suspense, useCallback, useEffect, useState } from 'react';
import { useRouter, useSearchParams } from 'next/navigation';
import { invoke } from '@tauri-apps/api/core';
import { ArrowLeft, Trash2 } from 'lucide-react';
import { toast } from 'sonner';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { AgentAction, CompletionIssueKind, FieldDef, PolicyView, ProfileView, RecordValue, UpdateResult, Value, kindName, kindOptions, recordFields } from '@/types/matchmaking';
import { RecordsInput } from '@/components/matchmaking/RecordsInput';
import { PreferencesPanel } from '@/components/matchmaking/PreferencesPanel';
import { setNavigationGuard } from '@/lib/navigation-guard';
import { MatchesPanel } from '@/components/matchmaking/MatchesPanel';
import { TelegramPanel } from '@/components/matchmaking/TelegramPanel';
import { PhotosPanel } from '@/components/matchmaking/PhotosPanel';
import { AiPanel } from '@/components/matchmaking/AiPanel';
import { AgentRunButton } from '@/components/matchmaking/AgentRunButton';
import { QuestionnairePanel } from '@/components/matchmaking/QuestionnairePanel';
import { useI18n } from '@/i18n';
import type { MessageKey } from '@/i18n/types';

const SOURCE_KEY: Record<string, MessageKey> = {
  user: 'profile.sourceUser',
  matchmaker: 'profile.sourceMatchmaker',
  questionnaire: 'profile.sourceQuestionnaire',
  ai_inferred: 'profile.sourceAi',
  rule_extracted: 'profile.sourceRule',
};

const ISSUE_KEY: Record<CompletionIssueKind, MessageKey> = {
  missing: 'profile.issueMissing',
  blank: 'profile.issueBlank',
  invalid: 'profile.issueInvalid',
  incomplete_record: 'profile.issueIncompleteRecord',
  count_mismatch: 'profile.issueCountMismatch',
  contradiction: 'profile.issueContradiction',
};

/** Free-text fields that accept an explicit "None / not applicable" phrase. */
const NOT_APPLICABLE_FIELDS = new Set([
  'health_notes', 'lifestyle_notes', 'birthplace', 'province', 'family_origin', 'financial_situation',
  'religion', 'occupation', 'father_occupation', 'mother_occupation',
]);

function ProfileEditor() {
  const router = useRouter();
  const { t, fmt, locale } = useI18n();
  const id = useSearchParams().get('id');
  const [fields, setFields] = useState<FieldDef[]>([]);
  const [profile, setProfile] = useState<ProfileView | null>(null);
  const [draft, setDraft] = useState<Record<string, Value | null>>({});
  const [saving, setSaving] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [intakeNote, setIntakeNote] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [agentActions, setAgentActions] = useState<AgentAction[]>([]);

  const load = useCallback(async () => {
    if (!id) return;
    setLoadError(null);
    try {
      const [f, p] = await Promise.all([
        invoke<FieldDef[]>('mm_list_fields'),
        invoke<ProfileView>('mm_get_profile', { id, locale }),
      ]);
      setFields(f);
      setProfile(p);
      setDraft({});
      invoke<string | null>('mm_intake_note', { id }).then(setIntakeNote).catch(() => setIntakeNote(null));
      invoke<PolicyView>('agent_get_policy', { profileId: id }).then((view) => setAgentActions(view.actions)).catch(() => setAgentActions([]));
    } catch (e) {
      setLoadError(`${e}`);
      toast.error(t('profile.loadToast', { error: `${e}` }));
    }
  }, [id, t]);

  useEffect(() => { void load(); }, [load]);

  const undoAgent = async (actionId: number) => {
    try {
      await invoke('agent_undo', { actionId, locale });
      toast.success(t('autonomy.undone'));
      await load();
    } catch (e) {
      toast.error(t('autonomy.undoFailed'), { description: `${e}` });
    }
  };

  const dirty = Object.keys(draft).length > 0;

  useEffect(() => {
    if (!dirty) return;
    const warn = (e: BeforeUnloadEvent) => { e.preventDefault(); e.returnValue = ''; };
    window.addEventListener('beforeunload', warn);
    return () => window.removeEventListener('beforeunload', warn);
  }, [dirty]);

  useEffect(() => {
    setNavigationGuard(dirty ? t('profile.unsavedConfirm') : null);
    return () => setNavigationGuard(null);
  }, [dirty, t]);

  const goTo = (path: string) => {
    if (dirty && !window.confirm(t('profile.unsavedConfirm'))) return;
    router.push(path);
  };

  if (!id) return <div className="p-6">{t('profile.noneSelected')}</div>;
  if (loadError && !profile)
    return (
      <div className="p-6 space-y-3">
        <div className="text-red-700">{t('profile.loadFailed', { error: loadError })}</div>
        <div className="flex gap-2">
          <Button variant="outline" onClick={() => void load()}>{t('profiles.retry')}</Button>
          <Button variant="ghost" onClick={() => router.push('/profiles')}>{t('profile.backToProfiles')}</Button>
        </div>
      </div>
    );
  if (!profile) return <div className="p-6 text-gray-500">{t('common.loading')}</div>;

  const current = (key: string): Value | undefined => {
    if (key in draft) return draft[key] ?? undefined;
    return profile.fields[key]?.value;
  };
  const setField = (key: string, v: Value | null) => setDraft((d) => ({ ...d, [key]: v }));

  const childrenDef = fields.find((f) => f.key === 'children');
  const childSubDefs = childrenDef ? recordFields(childrenDef.kind) : [];
  const childRows = current('children');
  const childrenApplicable = current('has_children') === true || (Array.isArray(childRows) && (childRows as RecordValue[]).length > 0);
  const big5Applicable =
    fields.some((f) => f.key.startsWith('big5_') && profile.fields[f.key]) ||
    profile.completion.issues.some((i) => i.field.startsWith('big5_'));
  const requiredHere = (def: FieldDef) =>
    def.required && (def.key === 'children' ? childrenApplicable : def.key.startsWith('big5_') ? big5Applicable : true);

  const save = async () => {
    if (Array.isArray(childRows)) {
      const incomplete = (childRows as RecordValue[]).some((row) =>
        childSubDefs.some((s) => row[s.key] === undefined || row[s.key] === null || row[s.key] === ''),
      );
      if (incomplete) {
        toast.error(t('profile.childrenIncomplete'));
        return;
      }
    }
    if (current('has_children') === true) {
      const count = current('children_count');
      const len = Array.isArray(childRows) ? (childRows as RecordValue[]).length : 0;
      if (typeof count === 'number' && count !== len) {
        toast.error(t('profile.childrenCountMismatch'));
        return;
      }
    }
    setSaving(true);
    try {
      const res = await invoke<UpdateResult>('mm_update_profile_fields', { id, values: draft, source: 'matchmaker', locale });
      setProfile(res.profile);
      setDraft({});
      if (res.rejected.length) toast.warning(t('profile.rejected', { fields: res.rejected.join(', ') }));
      else toast.success(t('profile.saved'));
    } catch (e) {
      toast.error(`${e}`);
    } finally {
      setSaving(false);
    }
  };

  const toggleActive = async () => {
    try {
      await invoke('mm_set_profile_active', { id, active: profile.status !== 'active', locale });
      await load();
    } catch (e) {
      toast.error(`${e}`);
    }
  };

  const remove = async () => {
    try {
      await invoke('mm_delete_profile', { id, locale });
      router.push('/profiles');
    } catch (e) {
      toast.error(`${e}`);
    }
  };

  const input = (def: FieldDef) => {
    const kind = kindName(def.kind);
    const v = current(def.key);
    const clearOnEmpty = (s: string, make: (s: string) => Value) => setField(def.key, s === '' ? null : make(s));
    if (kind === 'number')
      return <Input type="number" dir="ltr" value={typeof v === 'number' ? String(v) : ''} onChange={(e) => clearOnEmpty(e.target.value, Number)} />;
    if (kind === 'bool')
      return (
        <select className="border rounded-md px-2 py-2 text-sm bg-white w-full" value={typeof v === 'boolean' ? String(v) : ''}
          onChange={(e) => clearOnEmpty(e.target.value, (s) => s === 'true')}>
          <option value="">{t('profile.notSet')}</option>
          <option value="true">{t('profiles.yes')}</option>
          <option value="false">{t('profiles.no')}</option>
        </select>
      );
    if (kind === 'choice')
      return (
        <select className="border rounded-md px-2 py-2 text-sm bg-white w-full" value={typeof v === 'string' ? v : ''}
          onChange={(e) => clearOnEmpty(e.target.value, (s) => s)}>
          <option value="">{t('profile.notSet')}</option>
          {kindOptions(def.kind).map((o) => <option key={o} value={o}>{optionLabel(def, o, locale)}</option>)}
        </select>
      );
    if (kind === 'multi_choice') {
      const sel = Array.isArray(v) ? (v as string[]) : [];
      return (
        <div className="flex flex-wrap gap-3">
          {kindOptions(def.kind).map((o) => (
            <label key={o} className="flex items-center gap-1 text-sm">
              <input type="checkbox" checked={sel.includes(o)}
                onChange={(e) => {
                  const next = e.target.checked ? [...sel, o] : sel.filter((x) => x !== o);
                  setField(def.key, next.length ? next : null);
                }} />
              {optionLabel(def, o, locale)}
            </label>
          ))}
        </div>
      );
    }
    if (kind === 'records') {
      const entries = Array.isArray(v) ? (v as RecordValue[]).filter((x) => typeof x === 'object' && x !== null) : [];
      return (
        <RecordsInput
          defs={recordFields(def.kind)}
          entries={entries}
          entryLabel={def.key === 'children' ? t('profile.entryChild') : t('profile.entryGeneric')}
          addLabel={def.key === 'children' ? t('profile.addChild') : t('profile.addEntry')}
          onChange={(next) => setField(def.key, next)}
        />
      );
    }
    const textInput = <Input value={typeof v === 'string' ? v : ''} onChange={(e) => clearOnEmpty(e.target.value, (s) => s)} />;
    if (NOT_APPLICABLE_FIELDS.has(def.key)) {
      return (
        <div className="space-y-1">
          {textInput}
          <button type="button" className="text-xs text-blue-600 hover:underline" onClick={() => setField(def.key, t('profile.notApplicableValue'))}>
            {t('profile.notApplicableHint')}
          </button>
        </div>
      );
    }
    return textInput;
  };

  const residenceAnchorKey = fields.find((f) => f.key === 'city' || f.key === 'province')?.key;

  return (
    <div className="min-h-screen bg-gray-50">
      <div className="max-w-3xl mx-auto p-6 space-y-5">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-3">
            <button onClick={() => goTo('/profiles')} className="p-2 rounded-lg hover:bg-gray-200" aria-label={t('profiles.back')}>
              <ArrowLeft className="w-5 h-5 rtl-mirror" />
            </button>
            <h1 className="text-2xl font-semibold">
              {(profile.fields['full_name']?.value as string) || t('profiles.unnamed')}
            </h1>
            {profile.status === 'deactivated' && <span className="text-xs px-2 py-0.5 rounded bg-gray-200">{t('profiles.deactivated')}</span>}
          </div>
          <div className="flex items-center gap-2">
            <AgentRunButton profileId={id} disabled={dirty || saving || profile.status !== 'active'} onComplete={() => void load()} />
            <Button variant="outline" onClick={() => goTo(`/matches?profile=${encodeURIComponent(id)}`)}>{t('profile.trackedMatches')}</Button>
            <Button onClick={save} disabled={!dirty || saving}>{saving ? t('profile.saving') : t('profile.saveChanges')}</Button>
          </div>
        </div>

        <div className="bg-white rounded-lg border p-4 text-sm space-y-1">
          <div>
            {t('profile.completeness', { value: profile.completeness != null ? fmt.percent(profile.completeness) : t('profile.notAvailable') })}
          </div>
          {profile.completion.issues.length > 0 && (
            <div className="text-gray-600">
              <div className="font-medium text-gray-700">{t('profile.issuesTitle')}</div>
              <ul className="list-disc ms-5">
                {profile.completion.issues.map((issue, idx) => {
                  const def = fields.find((f) => f.key === issue.field);
                  const label = def ? fieldLabel(def, locale) : syntheticFieldLabel(issue.field, locale) ?? issue.field;
                  return (
                    <li key={`${issue.field}-${idx}`}>
                      {label}: {t(ISSUE_KEY[issue.kind])}
                      {issue.detail ? ` (${issue.detail})` : ''}
                    </li>
                  );
                })}
              </ul>
            </div>
          )}
        </div>

        {profile.issues.length > 0 && (
          <div className="bg-amber-50 border border-amber-200 rounded-lg p-3 text-sm">
            {profile.issues.map((i) => <div key={i.field}>{i.field}: {i.message}</div>)}
          </div>
        )}

        {intakeNote && (
          <div className="bg-white rounded-lg border p-4 text-sm">
            <div className="font-medium">{t('profile.intakeTitle')}</div>
            <p className="text-xs text-gray-500">{t('profile.intakeDesc')}</p>
            <pre dir="auto" className="mt-2 whitespace-pre-wrap font-sans text-xs text-gray-700 max-h-60 overflow-auto">{intakeNote}</pre>
          </div>
        )}

        <div className="bg-white rounded-lg border divide-y">
          {fields.map((def) => {
            const src = profile.fields[def.key]?.source;
            const agentAction = agentActions.find((action) => action.field === def.key);
            return (
              <React.Fragment key={def.key}>
                {def.key === residenceAnchorKey && (
                  <div className="px-4 py-2 bg-gray-50 text-xs font-medium text-gray-600">{t('profile.residenceHeading')}</div>
                )}
                <div className="p-4 grid grid-cols-3 gap-4 items-start">
                  <div>
                    <div className="text-sm font-medium">
                      {fieldLabel(def, locale)}
                      {requiredHere(def) && <span className="text-red-500"> *</span>}
                      {def.required && !requiredHere(def) && (def.key === 'children' || def.key.startsWith('big5_')) && (
                        <span className="text-xs text-gray-400"> ({t('profile.conditionalRequired')})</span>
                      )}
                    </div>
                    {def.sensitive && <div className="text-xs text-gray-500">{t('profile.sensitive')}</div>}
                    {agentAction && !(def.key in draft) && (
                      <div className="flex items-center gap-2 mt-1">
                        <span title={t('autonomy.aiBadgeTitle')} className="text-[10px] font-semibold px-1.5 py-0.5 rounded bg-violet-100 text-violet-700">{t('autonomy.aiBadge')}</span>
                        <button type="button" className="text-xs text-blue-600 hover:underline" onClick={() => void undoAgent(agentAction.id)}>{t('autonomy.undo')}</button>
                      </div>
                    )}
                    {src && !(def.key in draft) && <div className="text-xs text-gray-400">{SOURCE_KEY[src] ? t(SOURCE_KEY[src]) : src}</div>}
                  </div>
                  <div className="col-span-2">
                    {input(def)}
                    {def.key === 'children_count' && <p className="text-xs text-gray-500 mt-1">{t('profile.childrenHint')}</p>}
                  </div>
                </div>
              </React.Fragment>
            );
          })}
        </div>

        <QuestionnairePanel profileId={id} onScores={() => void load()} />

        <AiPanel profileId={id} fields={fields} onApplied={() => void load()} />

        <PreferencesPanel profileId={id} fields={fields} />

        <MatchesPanel profileId={id} />

        <TelegramPanel profileId={id} />

        <PhotosPanel profileId={id} />

        <div className="flex items-center justify-between pt-2">
          <Button variant="outline" onClick={toggleActive}>
            {profile.status === 'active' ? t('profile.deactivate') : t('profile.reactivate')}
          </Button>
          {confirmDelete ? (
            <div className="flex items-center gap-2 text-sm">
              <span>{t('profile.confirmDelete')}</span>
              <Button variant="destructive" size="sm" onClick={remove}>{t('common.delete')}</Button>
              <Button variant="ghost" size="sm" onClick={() => setConfirmDelete(false)}>{t('common.cancel')}</Button>
            </div>
          ) : (
            <Button variant="ghost" onClick={() => setConfirmDelete(true)}>
              <Trash2 className="w-4 h-4 me-1" /> {t('common.delete')}
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}

export default function ProfilePage() {
  const { t } = useI18n();
  const fallbackLoading = t('common.loading');
  return (
    <Suspense fallback={<div className="p-6 text-gray-500">{fallbackLoading}</div>}>
      <ProfileEditor />
    </Suspense>
  );
}
