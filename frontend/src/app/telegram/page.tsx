'use client';

import { fieldLabel } from '@/lib/field-label';
import React, { useCallback, useEffect, useMemo, useState } from 'react';
import { useRouter } from 'next/navigation';
import { invoke } from '@tauri-apps/api/core';
import { ArrowLeft } from 'lucide-react';
import { toast } from 'sonner';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { useI18n } from '@/i18n';
import { FieldDef, TelegramActivityItem, TelegramIdentityReview, TelegramInbox, TelegramStatus, kindName } from '@/types/matchmaking';

type MenuIcons = { entries: { key: string; label: string; id: string }[]; status: string | null };

function MenuIconSettings() {
  const { locale } = useI18n();
  const fa = locale === 'fa';
  const [bot, setBot] = useState('candidate');
  const [icons, setIcons] = useState<MenuIcons | null>(null);
  const [draft, setDraft] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    let active = true;
    setIcons(null);
    setDraft({});
    setFailed(false);
    const refresh = () => invoke<MenuIcons>('tg_menu_icons', { bot, locale })
      .then(result => { if (active) { setIcons(result); setFailed(false); } })
      .catch(() => { if (active) setFailed(true); });
    void refresh();
    const timer = setInterval(refresh, 5000);
    return () => { active = false; clearInterval(timer); };
  }, [bot, locale]);

  const save = async () => {
    setBusy(true);
    try {
      setIcons(await invoke<MenuIcons>('tg_menu_icons', {
        bot, locale, icons: Object.fromEntries((icons?.entries ?? []).map(entry => [entry.key, draft[entry.key] ?? entry.id])),
      }));
      setDraft({});
      toast.success(fa ? 'نمادهای منو ذخیره شدند.' : 'Menu icons saved.');
    } catch {
      toast.error(fa ? 'نمادها ذخیره نشدند. شناسه‌های عددی را بررسی کنید.' : 'Couldn’t save the icons. Check that each ID contains only digits.');
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="space-y-3 rounded-lg border p-4">
      <h2 className="font-medium">{fa ? 'نمادهای منوی تلگرام' : 'Telegram menu icons'}</h2>
      <label className="flex items-center gap-2">
        {fa ? 'ربات' : 'Bot'}
        <select className="rounded border bg-background p-1" value={bot} disabled={busy} onChange={event => setBot(event.target.value)}>
          <option value="candidate">{fa ? 'ربات مراجعان' : 'Candidate bot'}</option>
          <option value="staff">{fa ? 'ربات کارکنان' : 'Staff bot'}</option>
        </select>
      </label>
      <p className="text-sm text-muted-foreground">{fa ? 'شناسهٔ ایموجی سفارشی را وارد کنید. برای نمایش فقط متن، کادر را خالی بگذارید.' : 'Enter a custom emoji ID. Leave the field empty to show text only.'}</p>
      <p className="text-sm text-muted-foreground">{fa ? 'برای نمایش ایموجی سفارشی در گفتگوهای خصوصی، مالک ربات باید اشتراک تلگرام پرمیوم داشته باشد یا ربات باید نام کاربری اضافه‌ای از Fragment خریده باشد.' : 'For custom emoji in private chats, the bot owner needs Telegram Premium, or the bot needs an additional username purchased on Fragment.'}</p>
      {failed && <p role="status">{fa ? 'تنظیمات نمادها بارگیری نشد. دوباره تلاش می‌کنیم.' : 'Couldn’t load icon settings. Retrying…'}</p>}
      {icons && <>
        <p role="status" className="text-sm">
          {icons.status === 'unavailable'
            ? (fa ? 'تلگرام نمادها را نپذیرفت. دسترسی ایموجی سفارشی ربات را بررسی کنید و دوباره ذخیره کنید.' : 'Telegram rejected the icons. Check the bot’s custom emoji eligibility, then save the icons to try again.')
            : icons.status === 'available'
              ? (fa ? 'تلگرام نمادها را پذیرفت.' : 'Telegram accepted the icons.')
              : (fa ? 'تلگرام هنگام نمایش منو نمادها را بررسی می‌کند.' : 'Telegram checks the icons when the menu opens.')}
        </p>
        <div className="grid gap-2 sm:grid-cols-2">
          {icons.entries.map(entry => (
            <label key={entry.key} className="space-y-1 text-sm">
              <span>{entry.label}</span>
              <Input dir="ltr" inputMode="numeric" maxLength={32} value={draft[entry.key] ?? entry.id} onChange={event => setDraft(current => ({ ...current, [entry.key]: event.target.value }))} />
            </label>
          ))}
        </div>
        <Button onClick={() => void save()} disabled={busy}>{fa ? 'ذخیرهٔ نمادها' : 'Save menu icons'}</Button>
      </>}
    </section>
  );
}

export default function TelegramSettingsPage() {
  const { t, fmt, locale } = useI18n();
  const router = useRouter();
  const [status, setStatus] = useState<TelegramStatus | null>(null);
  const [token, setToken] = useState('');
  const [fields, setFields] = useState<FieldDef[]>([]);
  const [shared, setShared] = useState<Set<string>>(new Set());
  const [firstName, setFirstName] = useState(true);
  const [inbox, setInbox] = useState<TelegramInbox | null>(null);
  const [busy, setBusy] = useState(false);
  const [reviews, setReviews] = useState<TelegramIdentityReview[]>([]);
  const [activity, setActivity] = useState<TelegramActivityItem[]>([]);
  const identityLabel = locale === 'fa' ? 'بررسی هویت' : 'Identity reviews';
  const activityLabel = locale === 'fa' ? 'فعالیت‌ها' : 'Activity';

  const loadActivity = useCallback(async () => {
    const [nextReviews, nextActivity] = await Promise.all([
      invoke<TelegramIdentityReview[]>('tg_identity_reviews', { locale }),
      invoke<TelegramActivityItem[]>('tg_activity'),
    ]);
    setReviews(nextReviews);
    setActivity(nextActivity);
  }, [locale]);

  const resolveReview = async (chatId: number, action: string, profileId?: string) => {
    setBusy(true);
    try {
      await invoke('tg_resolve_identity_review', { chatId, action, profileId });
      await loadActivity();
    } catch (error) {
      toast.error(String(error));
    } finally {
      setBusy(false);
    }
  };

  const apply = useCallback((s: TelegramStatus) => {
    setStatus(s);
    setShared(new Set(s.introduction_fields));
    setFirstName(s.show_first_name);
  }, []);

  const load = useCallback(async () => {
    try {
      const [s, f, ib] = await Promise.all([
        invoke<TelegramStatus>('tg_get_status'),
        invoke<FieldDef[]>('mm_list_fields'),
        invoke<TelegramInbox>('tg_inbox'),
      ]);
      apply(s);
      setFields(f.filter((d) => kindName(d.kind) !== 'records' && !s.never_shared.includes(d.key)));
      setInbox(ib);
    } catch (e) {
      toast.error(`${e}`);
    }
  }, [apply]);

  useEffect(() => { void load(); }, [load]);
  useEffect(() => { void loadActivity().catch((error) => toast.error(String(error))); }, [loadActivity]);

  // keep the running/last-error indicators fresh while the page is open
  const [pollFailures, setPollFailures] = useState(0);
  useEffect(() => {
    const timer = setInterval(async () => {
      try {
        setStatus(await invoke<TelegramStatus>('tg_get_status'));
        setPollFailures(0);
      } catch {
        setPollFailures((n) => n + 1);
      }
    }, 5000);
    return () => clearInterval(timer);
  }, []);

  const act = async (fn: () => Promise<TelegramStatus>, ok?: string) => {
    setBusy(true);
    try {
      const s = await fn();
      setStatus(s);
      if (ok) toast.success(ok);
    } catch (e) {
      toast.error(`${e}`);
    } finally {
      setBusy(false);
    }
  };

  const saveSharing = () =>
    act(async () => {
      const s = await invoke<TelegramStatus>('tg_set_sharing', { fields: Array.from(shared), showFirstName: firstName });
      apply(s);
      return s;
    }, t('telegram.sharingSaved'));

  const sharedDirty = useMemo(
    () => status != null && (firstName !== status.show_first_name || shared.size !== status.introduction_fields.length || status.introduction_fields.some((k) => !shared.has(k))),
    [firstName, shared, status]
  );

  return (
    <div className="min-h-screen bg-gray-50">
      <div className="max-w-3xl mx-auto p-6 space-y-5">
        <div className="flex items-center gap-3">
          <button onClick={() => router.push('/')} className="p-2 rounded-lg hover:bg-gray-200" aria-label={t('profiles.back')}><ArrowLeft className="w-5 h-5 rtl-mirror" /></button>
          <div>
            <h1 className="text-2xl font-semibold">{t('telegram.title')}</h1>
            <p className="text-sm text-gray-500">{t('telegram.intro')}</p>
          </div>
        </div>

        {pollFailures >= 3 && (
          <div className="bg-red-50 border border-red-200 rounded p-2 text-sm text-red-800">
            {t('telegram.pollFailed', { count: fmt.number(pollFailures) })}
          </div>
        )}

        <div className="bg-white rounded-lg border p-4 space-y-3">
          <h2 className="font-medium">{identityLabel}</h2>
          <Button size="sm" variant="outline" onClick={() => void loadActivity().catch((error) => toast.error(String(error)))}>
            {locale === 'fa' ? 'تازه‌سازی' : 'Refresh'}
          </Button>
          {reviews.length === 0 && <p className="text-sm text-gray-500">{locale === 'fa' ? 'بررسی باز وجود ندارد.' : 'No open reviews.'}</p>}
          {reviews.map((review) => (
            <div key={review.chat_id} className="border-t pt-2 space-y-2">
              <p className="text-sm">{locale === 'fa' ? 'حساب تلگرام' : 'Telegram account'} <bdi>{review.chat_id}</bdi></p>
              <p className="text-sm">{locale === 'fa' ? 'دلیل' : 'Reason'}: {review.reason}</p>
              <p className="text-sm">{locale === 'fa' ? 'نوع تطابق' : 'Match type'}: {review.match_type}</p>
              <div className="flex flex-wrap gap-2">
                {review.profile_ids.map((profileId) => (
                  <Button key={profileId} size="sm" variant="outline" disabled={busy} onClick={() => void resolveReview(review.chat_id, 'link', profileId)}>
                    {locale === 'fa' ? 'اتصال به' : 'Link to'} <bdi>{profileId.slice(0, 8)}</bdi>
                  </Button>
                ))}
                <Button size="sm" variant="outline" disabled={busy} onClick={() => void resolveReview(review.chat_id, 'new')}>
                  {locale === 'fa' ? 'فرد دیگری است — ثبت‌نام' : 'Different person — register'}
                </Button>
                <Button size="sm" variant="outline" disabled={busy} onClick={() => void resolveReview(review.chat_id, 'code')}>
                  {locale === 'fa' ? 'درخواست کد مشاور' : 'Ask for a matchmaker code'}
                </Button>
              </div>
            </div>
          ))}
          <h2 className="font-medium">{activityLabel}</h2>
          {activity.map((item) => (
            <p className="text-sm" key={item.id}>
              {item.kind === 'delivery_failed' ? (locale === 'fa' ? 'ارسال ناموفق' : 'Delivery failed') : item.kind}
              {item.message_kind && <> · {item.message_kind}</>}
              {' · '}{new Date(item.created_at).toLocaleString(locale)}
              {item.error_category && <> · {item.error_category}</>}
              {item.profile_id && <> · <bdi>{item.profile_id.slice(0, 8)}</bdi></>}
            </p>
          ))}
        </div>

        <div className="bg-amber-50 border border-amber-200 rounded-lg p-4 text-sm space-y-1">
          <div className="font-medium">{t('telegram.privacyTitle')}</div>
          <p>{t('telegram.privacyLocal')}</p>
          <p>{t('telegram.privacyBot')}</p>
        </div>

        {status && (
          <div className="bg-white rounded-lg border p-4 space-y-3">
            <h2 className="font-medium">{t('telegram.botTitle')}</h2>
            {!status.configured && (
              <>
                <ol className="text-sm text-gray-600 list-decimal ps-5 space-y-1">
                  <li>{t('telegram.setupStep1')}</li>
                  <li>{t('telegram.setupStep2')}</li>
                  <li>{t('telegram.setupStep3')}</li>
                </ol>
                <div className="flex gap-2">
                  <Input type="password" dir="ltr" autoComplete="off" placeholder="123456789:AA…" value={token} onChange={(e) => setToken(e.target.value)} />
                  <Button disabled={busy || token.trim() === ''} onClick={() => act(async () => { const s = await invoke<TelegramStatus>('tg_save_token', { token }); setToken(''); return s; }, t('telegram.tokenAccepted'))}>{t('telegram.saveToken')}</Button>
                </div>
                <p className="text-xs text-gray-500">{t('telegram.envHint')}</p>
              </>
            )}
            {status.configured && (
              <div className="space-y-3">
                <div className="flex flex-wrap items-center gap-3 text-sm">
                  <span className={`px-2 py-0.5 rounded ${status.running ? 'bg-green-100 text-green-800' : 'bg-gray-100 text-gray-700'}`}>{status.running ? t('telegram.running') : t('telegram.stopped')}</span>
                  {status.bot_username && <bdi dir="ltr">@{status.bot_username}</bdi>}
                  <span className="text-gray-500">{t('telegram.tokenIn', { source: status.token_source ?? '' })}</span>
                  <div className="flex-1" />
                  {status.running ? (
                    <Button size="sm" variant="outline" disabled={busy} onClick={() => act(() => invoke<TelegramStatus>('tg_stop'))}>{t('telegram.stop')}</Button>
                  ) : (
                    <Button size="sm" disabled={busy} onClick={() => act(() => invoke<TelegramStatus>('tg_start'), t('telegram.botStarted'))}>{t('telegram.start')}</Button>
                  )}
                  <Button size="sm" variant="ghost" disabled={busy} onClick={() => act(() => invoke<TelegramStatus>('tg_clear_token'), t('telegram.tokenRemoved'))}>{t('telegram.removeToken')}</Button>
                </div>
                {status.last_error && <div dir="auto" className="bg-red-50 border border-red-200 rounded p-2 text-sm text-red-800">{status.last_error}</div>}
                <div className="text-xs text-gray-500">
                  {status.last_activity
                    ? t('telegram.activityLast', { updates: fmt.number(status.processed_updates), messages: fmt.number(status.sent_messages), time: fmt.dateTime(status.last_activity) })
                    : t('telegram.activityNone', { updates: fmt.number(status.processed_updates), messages: fmt.number(status.sent_messages) })}
                </div>
              </div>
            )}
          </div>
        )}

        <MenuIconSettings />
        <div className="bg-white rounded-lg border p-4 space-y-3">
          <h2 className="font-medium">{t('telegram.introTitle')}</h2>
          <p className="text-sm text-gray-600">{t('telegram.introDesc')}</p>
          <label className="flex items-center gap-2 text-sm"><input type="checkbox" checked={firstName} onChange={(e) => setFirstName(e.target.checked)} /> {t('telegram.showFirstNames')}</label>
          <div className="grid grid-cols-2 gap-1">
            {fields.map((f) => (
              <label key={f.key} className="flex items-center gap-2 text-sm">
                <input type="checkbox" checked={shared.has(f.key)} onChange={(e) => setShared((prev) => { const n = new Set(prev); if (e.target.checked) n.add(f.key); else n.delete(f.key); return n; })} />
                <bdi dir="auto">{fieldLabel(f, locale)}</bdi>
                {f.sensitive && <span className="text-xs px-1.5 rounded bg-amber-100 text-amber-800">{t('profile.sensitive')}</span>}
              </label>
            ))}
          </div>
          <div className="flex justify-end"><Button size="sm" disabled={busy || !sharedDirty} onClick={saveSharing}>{t('common.save')}</Button></div>
        </div>

        {inbox && (inbox.unread.length > 0 || inbox.requests.length > 0) && (
          <div className="bg-white rounded-lg border p-4 space-y-3">
            <h2 className="font-medium">{t('telegram.attentionTitle')}</h2>
            {inbox.unread.map((u) => (
              <button key={u.profile_id} className="w-full text-start flex items-center gap-3 hover:bg-gray-50 rounded p-2" onClick={() => router.push(`/profile?id=${encodeURIComponent(u.profile_id)}`)}>
                <span className="flex-1"><bdi dir="auto">{u.name || t('profiles.unnamed')}</bdi></span>
                <span className="text-xs px-2 py-0.5 rounded bg-blue-100 text-blue-800">{t(u.unread > 1 ? 'telegram.newMessageMany' : 'telegram.newMessageOne', { count: fmt.number(u.unread) })}</span>
              </button>
            ))}
            {inbox.requests.map((r) => (
              <div key={r.id} className="flex items-center gap-3 p-2 bg-red-50 rounded">
                <button className="flex-1 text-start" onClick={() => router.push(`/profile?id=${encodeURIComponent(r.profile_id)}`)}>
                  {t('telegram.deleteRequest', { name: r.name || t('profiles.unnamed'), date: fmt.date(r.created_at) })}
                </button>
                <Button size="sm" variant="outline" onClick={async () => { try { await invoke('tg_resolve_request', { id: r.id }); await load(); } catch (e) { toast.error(`${e}`); } }}>{t('telegram.markDone')}</Button>
              </div>
            ))}
            <p className="text-xs text-gray-500">{t('telegram.markDoneNote')}</p>
          </div>
        )}
      </div>
    </div>
  );
}
