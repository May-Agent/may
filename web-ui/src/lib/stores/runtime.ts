import { create } from 'zustand';
import type {
  BrowserLifecycleEvent,
  BrowserStatusPayload,
  CloudSessionEvent,
  NetworkAccessLogsResponse,
  ProfileSessions,
  RemoteAccessStatusResponse,
  RequestLogsResponse,
  SessionRuntimeSummary,
  SleepStatus,
  UiEvent,
} from '../types';
import { openUiEventStream } from '../api/events';
import { applyReminderReport } from '../api/sleep';
import { useSessionsStore } from './sessions';
import { useModelsStore } from './models';
import { useConfigStore } from './config';
import { useBrowserViewStore } from './browserView';
import { useInspectorStore } from './inspector';
import { useBotsStore } from './bots';
import type { NotificationMailboxEntry } from '../api/notifications';
import type { ApiPr } from '../api/prs';

/// Aggregated browser lifecycle snapshot: the runtime store keeps the
/// most recent lifecycle event plus a few derived counters so consumers
/// can render a compact status pill without replaying the full history.
export interface BrowserLifecycleSnapshot {
  last: BrowserLifecycleEvent | null;
  peerCount: number;
  takeoverSessionId: string | null;
  pageUrl: string | null;
  pageTitle: string | null;
  errorMessage: string | null;
}

const EMPTY_LIFECYCLE: BrowserLifecycleSnapshot = {
  last: null,
  peerCount: 0,
  takeoverSessionId: null,
  pageUrl: null,
  pageTitle: null,
  errorMessage: null,
};

interface MailboxEventPayload {
  items?: NotificationMailboxEntry[];
}

interface RuntimeState {
  connected: boolean;
  activeProfileId: string | null;
  browser: BrowserStatusPayload | null;
  browserLifecycle: BrowserLifecycleSnapshot;
  /** The last step of each cloud session's machine coming up. */
  cloudSessions: Record<string, CloudSessionEvent>;
  runtimes: Record<string, SessionRuntimeSummary>;
  profileSessions: ProfileSessions | null;
  mailbox: NotificationMailboxEntry[];
  networkAccess: NetworkAccessLogsResponse | null;
  requestLogs: RequestLogsResponse | null;
  remoteAccess: RemoteAccessStatusResponse | null;
  /** The user's sleep state; `null` until the first report. */
  sleep: SleepStatus | null;
  /** Health reminders to show, counted since this client attached. */
  sleepReminders: number;
  /** All tracked PRs pushed over `/api/events` (`topic = "prs"`). */
  prs: ApiPr[];
  /** Open PRs whose owning session was deleted. */
  orphanedPrs: ApiPr[];
  abort: (() => void) | null;

  connect: (profileId?: string | null) => Promise<void>;
  disconnect: () => void;
  reconnectForProfile: (profileId: string | null) => Promise<void>;
  seedProfileSessions: (profileId: string | null, payload: ProfileSessions) => void;
  setSessionRuntime: (sessionId: string, runtime: SessionRuntimeSummary) => void;
}

const SUBSCRIBED_TOPICS = [
  'config',
  'browser_status',
  'browser_lifecycle',
  'cloud_session',
  'profile_sessions',
  'session_runtimes',
  'remote_access',
  'sleep',
  'notification_mailbox',
  'network_access_logs',
  'request_logs',
  'prs',
  'bots',
];

function updateProfileSessionRuntimes(
  profileSessions: ProfileSessions | null,
  runtimes: Record<string, SessionRuntimeSummary>,
): ProfileSessions | null {
  if (!profileSessions) return null;
  const update = <T extends { id: string; runtime: SessionRuntimeSummary }>(item: T): T => {
    const runtime = runtimes[item.id];
    return runtime ? { ...item, runtime } : item;
  };
  return {
    ...profileSessions,
    pinned: profileSessions.pinned.map((item) =>
      item.type === 'session'
        ? update(item)
        : { ...item, sessions: item.sessions.map(update) },
    ),
    regular: profileSessions.regular.map(update),
    archived: profileSessions.archived.map(update),
  };
}

function findProfileSession(profileSessions: ProfileSessions, sessionId: string) {
  for (const item of profileSessions.pinned) {
    if (item.type === 'session') {
      if (item.id === sessionId) return item;
      continue;
    }
    const nested = item.sessions.find((session) => session.id === sessionId);
    if (nested) return nested;
  }
  return [...profileSessions.regular, ...profileSessions.archived].find(
    (session) => session.id === sessionId,
  );
}

function refreshChangedActiveSession(profileSessions: ProfileSessions) {
  const sessions = useSessionsStore.getState();
  const active = sessions.active;
  if (!active) return;
  const summary = findProfileSession(profileSessions, active.id);
  if (!summary?.updated_at || summary.updated_at === active.lastModified) return;
  void sessions.refreshActive(active.id);
}

function reduceLifecycle(
  prev: BrowserLifecycleSnapshot,
  event: BrowserLifecycleEvent,
): BrowserLifecycleSnapshot {
  switch (event.kind) {
    case 'peerConnected':
      return { ...prev, last: event, peerCount: event.count };
    case 'peerDisconnected':
      return { ...prev, last: event, peerCount: event.count };
    case 'takeoverChanged':
      return { ...prev, last: event, takeoverSessionId: event.sessionId };
    case 'navigating':
      return { ...prev, last: event, pageUrl: event.url, pageTitle: null };
    case 'pageLoaded':
      return {
        ...prev,
        last: event,
        pageUrl: event.url,
        pageTitle: event.title ?? prev.pageTitle,
      };
    case 'error':
      return { ...prev, last: event, errorMessage: event.message };
    case 'stopped':
      return { ...EMPTY_LIFECYCLE, last: event };
    case 'starting':
    case 'ready':
    case 'chromeFetching':
    case 'encoderStalled':
      return { ...prev, last: event, errorMessage: null };
  }
}

export const useRuntimeStore = create<RuntimeState>((set, get) => {
  /** Monotonic connect generation: a stale stream or abort must not clear
   * the state of the connection that replaced it. */
  let generation = 0;
  /** Reconnect timer after a dropped stream; cleared on disconnect. */
  let reconnectTimer: ReturnType<typeof setTimeout> | undefined;
  /** Backoff, reset on a clean connect. */
  let backoffMs = 1000;

  const scheduleReconnect = (gen: number, profileId: string | null) => {
    const delay = backoffMs;
    backoffMs = Math.min(backoffMs * 2, 30_000);
    reconnectTimer = setTimeout(() => {
      reconnectTimer = undefined;
      // Only the still-current generation may reopen the stream.
      if (gen === generation && get().abort === null && !get().connected) {
        void get().connect(profileId);
      }
    }, delay);
  };

  return {
    connected: false,
    activeProfileId: null,
    browser: null,
    browserLifecycle: EMPTY_LIFECYCLE,
    cloudSessions: {},
    runtimes: {},
    profileSessions: null,
    mailbox: [],
    networkAccess: null,
    requestLogs: null,
    remoteAccess: null,
    sleep: null,
    sleepReminders: 0,
    prs: [],
    orphanedPrs: [],
    abort: null,

    async connect(profileId = null) {
      if (get().abort) return;
      const gen = ++generation;
      const handle = await openUiEventStream(SUBSCRIBED_TOPICS, { profileId });
      // A newer connect or a disconnect arrived while the stream opened.
      if (gen !== generation) {
        handle.abort();
        return;
      }
      backoffMs = 1000;
      set({ abort: handle.abort, connected: true, activeProfileId: profileId ?? null });

      (async () => {
        try {
          for await (const evt of handle.events as AsyncGenerator<UiEvent>) {
          switch (evt.kind) {
            case 'heartbeat':
              break;
            case 'config':
              // Provider/model configuration changed server-side; refresh the
              // shared config snapshot and invalidate the cached models so both
              // reflect the change without a manual refresh.
              useConfigStore.getState().setConfig(evt.payload);
              void useModelsStore.getState().refresh();
              break;
            case 'browser_status':
              set({ browser: evt.payload });
              break;
            case 'browser_lifecycle': {
              const event = evt.payload;
              set((prev) => ({
                browserLifecycle: reduceLifecycle(prev.browserLifecycle, event),
              }));
              // The first time the agent drives the browser, show its screen
              // in the inspector's Browser tab (once per page load).
              if (event.kind === 'navigating' || event.kind === 'ready') {
                useBrowserViewStore.getState().revealBrowserOnce();
              }
              break;
            }
            case 'cloud_session': {
              const step = evt.payload;
              set((prev) => ({
                cloudSessions: { ...prev.cloudSessions, [step.sessionId]: step },
              }));
              // A suspended session read nothing; once its codespace serves
              // it again, its history and state are there to read.
              if (
                step.phase === 'ready' &&
                useSessionsStore.getState().suspended[step.sessionId] &&
                useSessionsStore.getState().active?.id === step.sessionId
              ) {
                void useSessionsStore.getState().refreshActive(step.sessionId);
              }
              break;
            }
            case 'profile_sessions': {
              const profileSessions = evt.payload.profileSessions;
              set({ profileSessions });
              refreshChangedActiveSession(profileSessions);
              break;
            }
            case 'session_runtimes': {
              const next: Record<string, SessionRuntimeSummary> = {};
              for (const r of evt.payload.sessions) next[r.sessionId] = r.runtime;
              set((prev) => ({
                runtimes: next,
                profileSessions: updateProfileSessionRuntimes(prev.profileSessions, next),
              }));
              const activeId = useSessionsStore.getState().active?.id;
              if (activeId) {
                const match = evt.payload.sessions.find((r) => r.sessionId === activeId);
                if (match) {
                  useSessionsStore.getState().updateRuntime(activeId, match.runtime);
                }
              }
              break;
            }
            case 'notification_mailbox': {
              const payload = evt.payload as MailboxEventPayload;
              set({ mailbox: payload.items ?? [] });
              break;
            }
            case 'network_access_logs':
              set({ networkAccess: evt.payload });
              break;
            case 'request_logs':
              set({ requestLogs: evt.payload });
              break;
            case 'remote_access':
              set({ remoteAccess: evt.payload.status });
              break;
            case 'sleep': {
              const { remind } = applyReminderReport(
                { seen: get().sleep?.reminders ?? null },
                evt.payload.reminders,
              );
              set((state) => ({
                sleep: evt.payload,
                sleepReminders: state.sleepReminders + (remind ? 1 : 0),
              }));
              break;
            }
            case 'prs': {
              const prs = evt.payload.prs ?? [];
              const orphanedPrs = prs.filter((pr) => pr.orphaned && pr.state === 'open');
              set({ prs, orphanedPrs });
              const activeId = useSessionsStore.getState().active?.id;
              if (activeId) {
                void useInspectorStore.getState().loadPrs(activeId);
              }
              break;
            }
            case 'bot_state':
              useBotsStore.getState().applyBotStateEvent(evt.payload);
              break;
            case 'bot_chat':
              useBotsStore.getState().applyBotChatEvent(evt.payload);
              break;
            case 'bot_trace':
              useBotsStore.getState().applyBotTraceEvent(evt.payload);
              break;
            case 'bot_approval':
              useBotsStore.getState().applyBotApprovalEvent(evt.payload);
              break;
            case 'bot_memory':
              useBotsStore.getState().applyBotMemoryEvent(evt.payload);
              break;
            default:
              break;
          }
        }
      } catch {
        // stream aborted or network dropped
      } finally {
        // A superseded connection does not touch the live state and
        // never schedules a reconnect — `gen !== generation` means either
        // a newer connect or an explicit disconnect arrived first.
        if (gen === generation) {
          set({ connected: false, abort: null });
          scheduleReconnect(gen, profileId ?? null);
        }
      }
    })();
  },

  disconnect() {
    generation += 1;
    if (reconnectTimer) {
      clearTimeout(reconnectTimer);
      reconnectTimer = undefined;
    }
    get().abort?.();
    set({ abort: null, connected: false });
  },

  async reconnectForProfile(profileId) {
    const { activeProfileId, abort } = get();
    if (activeProfileId === profileId && abort) return;
    // Bump the generation before aborting so the dropped stream's
    // finally cannot clear this new state or schedule a reconnect.
    generation += 1;
    if (reconnectTimer) {
      clearTimeout(reconnectTimer);
      reconnectTimer = undefined;
    }
    abort?.();
    set({
      abort: null,
      connected: false,
      activeProfileId: profileId,
      profileSessions: null,
    });
    await get().connect(profileId);
  },

  seedProfileSessions(profileId, payload) {
    if (payload.profile.id !== profileId) return;
    if (get().profileSessions) return;
    set({ profileSessions: payload });
  },

  setSessionRuntime(sessionId, runtime) {
    set((prev) => {
      const next = { ...prev.runtimes, [sessionId]: runtime };
      return {
        runtimes: next,
        profileSessions: updateProfileSessionRuntimes(prev.profileSessions, next),
      };
    });
  },
  };
});
