'use client';

import React, { useEffect, useRef, useState } from 'react';
import { useRouter } from 'next/navigation';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { ArrowLeft, FileUp, ImagePlus, ListOrdered, CheckCheck, Loader2 } from 'lucide-react';
import { toast } from 'sonner';
import { Button } from '@/components/ui/button';
import { Textarea } from '@/components/ui/textarea';
import { AgentRunButton } from '@/components/matchmaking/AgentRunButton';
import { ExtractionModeSelect } from '@/components/matchmaking/ExtractionModeSelect';
import { AddPhotosResult, AiExtraction, ExtractionMode, ExtractionPresetsView, IntakeAcceptReport, IntakeBatchReport, IntakeEntryReport } from '@/types/matchmaking';
import { useI18n } from '@/i18n';
import type { Translate } from '@/lib/conditions';
import { describeRejections } from '@/lib/photo-rejections';
import { DEFAULT_EXTRACTION_MODE, llmStatusKey, modeLabelKey } from '@/lib/extraction-mode';
import { bulkFieldPlan, countEntries } from '@/lib/intake';

const readFile = async (file: File, t: Translate): Promise<{ text: string | null; entries: string[] | null }> => {
  const raw = await file.text();
  if (file.name.toLowerCase().endsWith('.json')) {
    // The file is already split into entries: hand the strings straight to the command so it is not split twice.
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch (e) {
      throw new Error(t('intake.invalidJson', { error: `${e}` }));
    }
    if (!Array.isArray(parsed) || parsed.some((x) => typeof x !== 'string')) {
      throw new Error(t('intake.jsonShape'));
    }
    return { text: null, entries: parsed as string[] };
  }
  return { text: raw, entries: null };
};

/** Upsert one live entry into a report by its 1-based index, then recompute the run totals from the rows. */
const upsertEntry = (report: IntakeBatchReport, entry: IntakeEntryReport): IntakeBatchReport => {
  const entries = [...report.entries];
  const at = entries.findIndex((e) => e.index === entry.index);
  if (at >= 0) entries[at] = entry; else entries.push(entry);
  entries.sort((a, b) => a.index - b.index);
  return {
    ...report,
    entries,
    created: entries.filter((e) => e.outcome !== 'dropped').length,
    dropped: entries.filter((e) => e.outcome === 'dropped').length,
    suggestions: entries.reduce((sum, e) => sum + e.suggestions, 0),
  };
};

const emptyReport = (batchId: string): IntakeBatchReport => ({
  batch_id: batchId,
  target_profile_id: null,
  parsed: true,
  note: null,
  fields: [],
  with_preferences: false,
  entries: [],
  created: 0,
  dropped: 0,
  suggestions: 0,
});

export default function IntakePage() {
  const router = useRouter();
  const { t, fmt, locale } = useI18n();
  const [target, setTarget] = useState('');
  const [corpus, setCorpus] = useState('');
  const [entries, setEntries] = useState<string[] | null>(null);
  const [fileName, setFileName] = useState<string | null>(null);
  const [batchId, setBatchId] = useState<string | null>(null);
  const [report, setReport] = useState<IntakeBatchReport | null>(null);
  const [accepted, setAccepted] = useState<IntakeAcceptReport | null>(null);
  const [presets, setPresets] = useState<ExtractionPresetsView | null>(null);
  const [presetId, setPresetId] = useState('');
  const [withPreferences, setWithPreferences] = useState(false);
  const [busy, setBusy] = useState(false);
  const [phase, setPhase] = useState<'idle' | 'reading' | 'accepting'>('idle');
  const [elapsed, setElapsed] = useState(0);
  const [addingPhotos, setAddingPhotos] = useState<string | null>(null);
  const [mode, setMode] = useState<ExtractionMode>(DEFAULT_EXTRACTION_MODE);
  const [runMode, setRunMode] = useState<ExtractionMode>(DEFAULT_EXTRACTION_MODE);
  const [retrying, setRetrying] = useState<number | null>(null);
  // Inline photo results per profile, so a row keeps its own feedback instead of relying only on a toast.
  const [photoResults, setPhotoResults] = useState<Record<string, { added: number; rejected: string }>>({});
  // The batch id the live `intake-entry-ready` events belong to, set before the run so early events match.
  const batchIdRef = useRef<string | null>(null);

  /** Attach the photo(s) the matchmaker picks to one report row's profile. Only ready JPEG, PNG or WebP are kept. */
  const addPhotos = async (profileId: string) => {
    setAddingPhotos(profileId);
    setPhotoResults((cur) => {
      if (!(profileId in cur)) return cur;
      const next = { ...cur };
      delete next[profileId];
      return next;
    });
    try {
      let paths: string[];
      try {
        paths = await invoke<string[]>('mm_pick_photo_files', { locale });
      } catch (e) {
        toast.error(t('photosPanel.pickFailed', { error: `${e}` }));
        return;
      }
      if (paths.length === 0) return;
      try {
        const res = await invoke<AddPhotosResult>('mm_add_profile_photos', { profileId, paths, locale });
        setPhotoResults((cur) => ({
          ...cur,
          [profileId]: {
            added: res.photos.length,
            rejected: res.rejected.length > 0 ? describeRejections(res.rejected, t) : '',
          },
        }));
        if (res.photos.length > 0) toast.success(t('photosPanel.added', { count: fmt.number(res.photos.length) }));
        if (res.rejected.length > 0) {
          toast.warning(t('photosPanel.rejected', { items: describeRejections(res.rejected, t) }));
        }
      } catch (e) {
        toast.error(t('photosPanel.addFailed', { error: `${e}` }));
      }
    } finally {
      setAddingPhotos(null);
    }
  };

  useEffect(() => {
    if (phase === 'idle') {
      setElapsed(0);
      return;
    }
    const started = Date.now();
    const timer = setInterval(() => setElapsed(Math.floor((Date.now() - started) / 1000)), 1000);
    return () => clearInterval(timer);
  }, [phase]);

  useEffect(() => {
    let saved: string | null = null;
    try {
      saved = window.localStorage.getItem('intake:lastBatch');
    } catch {
      saved = null;
    }
    if (!saved) return;
    const id = saved;
    invoke<IntakeBatchReport>('ai_intake_report', { batchId: id })
      .then((r) => {
        setBatchId(id);
        setReport(r);
      })
      .catch(() => {
        try {
          window.localStorage.removeItem('intake:lastBatch');
        } catch {}
      });
  }, []);

  useEffect(() => {
    let cancelled = false;
    invoke<ExtractionPresetsView>('mm_extraction_presets', { locale })
      .then((view) => {
        if (cancelled) return;
        setPresets(view);
      })
      .catch(() => { /* presets are optional: every eligible field is read without one */ });
    return () => { cancelled = true; };
  }, [locale]);

  // Per-entry progress while a run is in flight: rows appear as their rule pass finishes, then update when the
  // entry is done. Only events for the current batch are applied.
  useEffect(() => {
    const un = listen<{ batch_id: string; entry: IntakeEntryReport }>('intake-entry-ready', (ev) => {
      if (ev.payload.batch_id !== batchIdRef.current) return;
      setReport((cur) => {
        const base = cur && cur.batch_id === ev.payload.batch_id ? cur : emptyReport(ev.payload.batch_id);
        return upsertEntry(base, ev.payload.entry);
      });
    });
    return () => { void un.then((f) => f()); };
  }, []);

  const loadFile = async (file: File) => {
    try {
      const r = await readFile(file, t);
      setEntries(r.entries);
      setCorpus(r.text ?? '');
      setFileName(file.name);
      setReport(null);
      setAccepted(null);
      setBatchId(null);
      toast.success(t('intake.loadedFile', { name: file.name }));
    } catch (e) {
      toast.error(`${e}`);
    }
  };

  const run = async () => {
    if (!corpus.trim() && !entries?.length) {
      toast.error(t('intake.emptyCorpus'));
      return;
    }
    setBusy(true);
    setPhase('reading');
    setAccepted(null);
    setRunMode(mode);
    try {
      const id = `intake-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
      batchIdRef.current = id;
      const plan = bulkFieldPlan(presets?.presets.find((p) => p.id === presetId) ?? null, presets?.fields ?? []);
      const r = await invoke<IntakeBatchReport>('ai_intake_batch', {
        target: target.trim() || null,
        targetText: entries ? null : corpus,
        entries: entries ?? null,
        batchId: id,
        presetId: presetId || null,
        fields: plan.fields,
        withPreferences: mode === 'rules_only' ? false : withPreferences,
        locale,
        extractionMode: mode,
      });
      setBatchId(id);
      setReport(r);
      try {
        window.localStorage.setItem('intake:lastBatch', id);
      } catch {}
      if (!r.parsed) toast.message(t('intake.nothingRead'), { description: r.note ?? undefined });
      else toast.success(t('intake.createdToast', { created: fmt.number(r.created), suggestions: fmt.number(r.suggestions) }));
    } catch (e) {
      toast.error(`${e}`);
    } finally {
      batchIdRef.current = null;
      setBusy(false);
      setPhase('idle');
    }
  };

  const acceptAll = async () => {
    if (!batchId) return;
    setBusy(true);
    setPhase('accepting');
    try {
      const r = await invoke<IntakeAcceptReport>('ai_intake_accept_all', { batchId });
      setAccepted(r);
      toast.success(t('intake.acceptedToast', { accepted: fmt.number(r.accepted), skipped: fmt.number(r.skipped) }));
    } catch (e) {
      toast.error(`${e}`);
    } finally {
      setBusy(false);
      setPhase('idle');
    }
  };

  /** Retry one AI-only entry through the single-profile command, reusing the run's resolved field list. */
  const retryEntry = async (entry: IntakeEntryReport) => {
    if (!entry.profile_id) return;
    setRetrying(entry.index);
    try {
      const view = await invoke<AiExtraction>('ai_extract_profile', {
        profileId: entry.profile_id,
        extraText: null,
        locale,
        fields: report?.fields.length ? report.fields : null,
        withPreferences: report?.with_preferences ?? false,
        extractionMode: runMode,
      });
      setReport((cur) => {
        if (!cur) return cur;
        const patched: IntakeEntryReport = {
          ...entry,
          suggestions: view.suggestions.length,
          rule_count: view.rule_count,
          ai_count: view.ai_count,
          asked_fields: view.asked_fields,
          dropped: view.dropped,
          llm_status: view.llm_status,
          outcome: view.rule_count > 0 || view.ai_count > 0 ? 'parsed' : 'created',
          reason: view.llm_status === 'unavailable' ? (cur.note ?? view.llm_error) : view.llm_error,
        };
        return upsertEntry(cur, patched);
      });
    } catch (e) {
      toast.error(`${e}`);
    } finally {
      setRetrying(null);
    }
  };

  const selectedPreset = presets?.presets.find((p) => p.id === presetId) ?? null;
  const plan = bulkFieldPlan(selectedPreset, presets?.fields ?? []);
  const rulesOnlyPresetAnalysis = mode === 'rules_only' && withPreferences;
  const fieldLabel = (key: string) => presets?.fields.find((f) => f.key === key)?.label ?? key;

  const choosePreset = (id: string) => {
    setPresetId(id);
    const preset = presets?.presets.find((p) => p.id === id) ?? null;
    setWithPreferences(preset?.with_preferences ?? false);
  };

  return (
    <div className="min-h-screen bg-gray-50">
      <div className="max-w-3xl mx-auto p-6 space-y-5">
        <div className="flex items-center gap-3">
          <button onClick={() => router.push('/profiles')} className="p-2 rounded-lg hover:bg-gray-200" aria-label={t('profiles.back')}>
            <ArrowLeft className="w-5 h-5 rtl-mirror" />
          </button>
          <div>
            <h1 className="text-2xl font-semibold">{t('intake.title')}</h1>
            <p className="text-sm text-gray-500">{t('intake.intro')}</p>
          </div>
        </div>

        <div className="bg-white rounded-lg border p-4 space-y-2">
          <div className="text-sm font-medium">{t('intake.targetTitle')}</div>
          <p className="text-xs text-gray-500">{t('intake.targetDesc')}</p>
          <Textarea dir="auto" value={target} onChange={(e) => setTarget(e.target.value)} placeholder={t('intake.targetPlaceholder')} />
        </div>

        <div className="bg-white rounded-lg border p-4 space-y-3">
          <div className="flex items-center justify-between">
            <div>
              <div className="text-sm font-medium">{t('intake.corpusTitle')}</div>
              <p className="text-xs text-gray-500">{t('intake.corpusDesc')}</p>
            </div>
            <label className="flex items-center gap-2 text-sm cursor-pointer">
              <input
                type="file"
                accept=".txt,.json,text/plain,application/json"
                className="hidden"
                onChange={(e) => { const f = e.target.files?.[0]; if (f) void loadFile(f); e.target.value = ''; }}
              />
              <span className="inline-flex items-center gap-1 px-3 py-1.5 border rounded-md hover:bg-gray-50">
                <FileUp className="w-4 h-4" /> {fileName ? t('intake.replaceFile') : t('intake.loadFile')}
              </span>
            </label>
          </div>

          {fileName && <div className="text-xs text-gray-500">{entries ? t('intake.loadedEntries', { name: fileName, count: fmt.number(entries.length) }) : t('intake.loadedFile', { name: fileName })}</div>}

          <Textarea
            dir="auto"
            value={corpus}
            onChange={(e) => { setCorpus(e.target.value); setEntries(null); setFileName(null); }}
            placeholder={t('intake.corpusPlaceholder')}
            className="min-h-[180px] font-mono text-xs"
          />

          {presets && presets.presets.length > 0 && (
            <label className="flex flex-wrap items-center gap-2 text-sm">
              <span className="text-xs text-gray-500">{t('aiPanel.presetLabel')}</span>
              <select className="border rounded-md px-2 py-1 text-sm" value={presetId} onChange={(e) => choosePreset(e.target.value)}>
                <option value="">{t('intake.allFields')}</option>
                {presets.presets.map((p) => <option key={p.id} value={p.id}>{p.name}{p.is_default ? t('aiPanel.presetDefaultTag') : ''}</option>)}
              </select>
            </label>
          )}

          {presets && plan.status === 'missing_fields' && (
            <p className="text-xs text-amber-700">{t('intake.presetMissingFields', { fields: plan.missing.join(t('aiPanel.listSeparator')) })}</p>
          )}
          {presets && plan.status === 'no_fields' && <p className="text-xs text-amber-700">{t('intake.noEligibleFields')}</p>}
          <label className="flex items-start gap-2 text-xs text-gray-600">
            <input
              type="checkbox"
              className="mt-0.5"
              checked={withPreferences && mode !== 'rules_only'}
              disabled={mode === 'rules_only'}
              onChange={(e) => setWithPreferences(e.target.checked)}
            />
            <span>{t('aiPanel.withPreferences')}</span>
          </label>

          <ExtractionModeSelect value={mode} onChange={setMode} disabled={busy} />
          <p className="text-xs text-gray-500">{t('extraction.runningAs', { mode: t(modeLabelKey(mode)) })}</p>
          {rulesOnlyPresetAnalysis && <p className="text-xs text-amber-700">{t('intake.rulesOnlyAnalysis')}</p>}

          <div className="flex flex-wrap gap-2">
            <Button onClick={run} disabled={busy}>{busy ? t('intake.working') : t('intake.create')}</Button>
            {batchId && report?.parsed && mode !== 'rules_only' && <AgentRunButton batchId={batchId} disabled={busy} />}
            {report?.target_profile_id && (
              <Button variant="outline" onClick={() => router.push(`/profile?id=${encodeURIComponent(report.target_profile_id!)}`)}>
                <ListOrdered className="w-4 h-4 me-1" /> {t('intake.showRanked')}
              </Button>
            )}
            {batchId && report?.parsed && (
              <Button variant="outline" onClick={acceptAll} disabled={busy}>
                <CheckCheck className="w-4 h-4 me-1" /> {t('intake.acceptAll')}
              </Button>
            )}
          </div>
        </div>

        {phase !== 'idle' && (
          <div className="bg-white rounded-lg border p-4 space-y-2" role="status" aria-live="polite">
            <div className="flex items-center gap-2 text-sm font-medium">
              <Loader2 className="w-4 h-4 animate-spin" />
              {phase === 'reading'
                ? t(countEntries(corpus, entries) === 1 ? 'intake.readingOne' : 'intake.readingMany', { count: fmt.number(countEntries(corpus, entries)) })
                : t('intake.accepting')}
              <span className="text-gray-500 font-normal">{t('intake.seconds', { count: fmt.number(elapsed) })}</span>
            </div>
            <div className="h-1.5 bg-gray-100 rounded overflow-hidden">
              <div className="h-full w-1/3 bg-blue-500 rounded animate-pulse" />
            </div>
            <p className="text-xs text-gray-500">
              {phase === 'reading'
                ? t('intake.readingHint')
                : t('intake.acceptingHint')}
            </p>
          </div>
        )}

        {report && (
          <div className="bg-white rounded-lg border">
            <div className="p-4 border-b">
              <div className="font-medium">{t('intake.result')}</div>
              <div className="text-sm text-gray-500">
                {t('intake.summary', { created: fmt.number(report.created), dropped: fmt.number(report.dropped), suggestions: fmt.number(report.suggestions) })}
              </div>
              <div className="text-xs text-gray-500">{t('extraction.resultHeader', { mode: t(modeLabelKey(runMode)) })}</div>
              {report.fields.length > 0 && (
                <div className="text-xs text-gray-500">
                  {t('intake.requestedFields', { count: fmt.number(report.fields.length), fields: report.fields.map(fieldLabel).join(t('aiPanel.listSeparator')) })}
                </div>
              )}
              {report.with_preferences && <div className="text-xs text-gray-500">{t('aiPanel.withPreferences')}</div>}
              {!report.parsed && report.note && (
                <div className="mt-1 text-sm text-amber-800 bg-amber-50 rounded p-2">{report.note}</div>
              )}
            </div>
            <div className="divide-y">
              {report.entries.map((e) => (
                <div key={e.index} className="p-3 flex flex-wrap items-start gap-3 text-sm">
                  <span className="text-gray-400 w-8 shrink-0">#{fmt.number(e.index)}</span>
                  <div className="flex-1 min-w-0">
                    <div className="font-medium truncate"><bdi>{e.label}</bdi></div>
                    {e.reason && <div className="text-xs text-amber-700">{e.reason}</div>}
                    {!e.profile_id && <div className="text-xs text-gray-500">{t('intake.photosNeedProfile')}</div>}
                    <div className="text-xs text-gray-500">
                      {t('intake.sourceBreakdown', { rules: fmt.number(e.rule_count), ai: fmt.number(e.ai_count) })}
                      {(() => {
                        const key = llmStatusKey(e.llm_status);
                        return key && e.llm_status !== 'ok' ? <span> · {t(key)}</span> : null;
                      })()}
                    </div>
                    {e.asked_fields.length > 0 && (
                      <div className="text-xs text-gray-500">{t('intake.modelAsked', { count: fmt.number(e.asked_fields.length) })}</div>
                    )}
                    {e.dropped.length > 0 && (
                      <details className="text-xs text-gray-500 mt-1">
                        <summary className="cursor-pointer">
                          {e.dropped.length === 1 ? t('intake.discardedOne') : t('intake.discardedMany', { count: fmt.number(e.dropped.length) })}
                        </summary>
                        <ul className="list-disc ps-5 mt-1">
                          {e.dropped.map((d, i) => <li key={i} dir="auto">{d}</li>)}
                        </ul>
                      </details>
                    )}
                    {(() => {
                      const result = e.profile_id ? photoResults[e.profile_id] : undefined;
                      if (!result) return null;
                      return (
                        <div className="text-xs mt-1 space-y-0.5">
                          {result.added > 0 && (
                            <div className="text-green-700">{t('photosPanel.added', { count: fmt.number(result.added) })}</div>
                          )}
                          {result.rejected && <div className="text-amber-700">{t('photosPanel.rejected', { items: result.rejected })}</div>}
                        </div>
                      );
                    })()}
                  </div>
                  <span className={`text-xs px-2 py-0.5 rounded shrink-0 ${e.outcome === 'dropped' ? 'bg-red-100 text-red-800' : e.outcome === 'parsed' ? 'bg-green-100 text-green-800' : 'bg-gray-100 text-gray-700'}`}>
                    {e.outcome === 'parsed' ? t('intake.outcomeParsed') : e.outcome === 'dropped' ? t('intake.outcomeDropped') : e.outcome}
                  </span>
                  <span className="text-xs text-gray-500 w-16 text-end shrink-0">{t('intake.suggestionsShort', { count: fmt.number(e.suggestions) })}</span>
                  <div className="flex w-full flex-wrap items-center justify-end gap-3 sm:w-auto sm:shrink-0">
                    {runMode === 'ai_only' && e.profile_id && (e.llm_status === 'failed' || e.llm_status === 'unavailable') && (
                      <Button size="sm" variant="outline" disabled={busy || retrying !== null} onClick={() => void retryEntry(e)}>
                        {retrying === e.index ? t('intake.working') : t('extraction.retry')}
                      </Button>
                    )}
                    {e.profile_id && (
                      <>
                      <button
                        className="text-xs text-gray-600 hover:underline shrink-0 inline-flex items-center gap-1 disabled:opacity-50"
                        onClick={() => void addPhotos(e.profile_id!)}
                        disabled={addingPhotos !== null}
                      >
                        {addingPhotos === e.profile_id
                          ? <Loader2 className="w-3 h-3 animate-spin" aria-hidden />
                          : <ImagePlus className="w-3 h-3" aria-hidden />}
                        {t('photosPanel.add')}
                      </button>
                      <button className="text-xs text-blue-600 hover:underline shrink-0" onClick={() => router.push(`/profile?id=${encodeURIComponent(e.profile_id!)}`)}>
                        {t('intake.open')}
                      </button>
                      </>
                    )}
                  </div>
                </div>
              ))}
            </div>
          </div>
        )}

        {accepted && (
          <div className="bg-white rounded-lg border p-4 text-sm">
            <div className="font-medium">{t('intake.batchAccept')}</div>
            <div className="text-gray-500">
              {t('intake.acceptSummary', { accepted: fmt.number(accepted.accepted), skipped: fmt.number(accepted.skipped) })}
              {accepted.skipped > 0 && t('intake.acceptRefused')}
            </div>
            {accepted.fields.length > 0 && <div className="mt-1 text-xs text-gray-500">{t('intake.fieldsList', { fields: accepted.fields.join(', ') })}</div>}
          </div>
        )}
      </div>
    </div>
  );
}
