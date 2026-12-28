// Events are wakeups. Only a successfully applied frame advances the cursor.
export interface Cursor { stream: string; seq: number }
export interface Prompt { id: string; question: string; criterion: number; expires_ms: number | null }
export interface GoalSpec {
  title: string;
  baseline_commit: string;
  criteria: string[];
  delivery_boundary: string;
  allowed_scope: string[];
}
export type Authority = 'available' | 'headless' | 'embedded' | 'unconfirmed';
export interface Goal {
  id: string;
  title: string;
  version: number;
  revision: number;
  control: 'Running' | 'Paused' | 'Cancelled';
  control_version: number;
  stage: 'acknowledge' | 'work' | 'deliver' | 'verify' | 'settled' | null;
  spec: GoalSpec | null;
  context: string[] | null;
  prompts: Prompt[];
}
export interface Frame {
  cursor: Cursor;
  reset: boolean;
  authority: Authority;
  can_control: boolean;
  now_ms: number;
  events: { seq: number; goal: string; version: number }[];
  goals: Goal[];
}
export interface View {
  goals: Goal[];
  newPrompts: Prompt[];
  authority: Authority;
  can_control: boolean;
}
export interface GoalCommand {
  id: string;
  goal: string;
  expected_version: number;
  expected_control: number;
  change:
    | { kind: 'append_context'; text: string }
    | { kind: 'revise'; spec: GoalSpec }
    | { kind: 'pause' | 'cancel' | 'resume' };
}
export interface GoalReceipt {
  id: string; goal: string; version: number; control_version: number; revision: number; cursor: Cursor;
}

const listeners = new Set<(workspace?: string) => void>();
export function wakeGoals(workspace?: string) {
  for (const listener of listeners) listener(workspace);
}
export function listenGoals(workspace: string, refresh: () => void) {
  const wake = (id?: string) => { if (!id || id === workspace) refresh(); };
  listeners.add(wake);
  return () => { listeners.delete(wake); };
}

function count(value: number): boolean {
  return Number.isSafeInteger(value) && value >= 0;
}

function hasEnvelope(frame: Frame): boolean {
  return !!frame?.cursor && typeof frame.cursor.stream === 'string' && !!frame.cursor.stream &&
    count(frame.cursor.seq) && count(frame.now_ms) && typeof frame.reset === 'boolean' &&
    typeof frame.can_control === 'boolean' && Array.isArray(frame.events) && Array.isArray(frame.goals) &&
    ['available', 'headless', 'embedded', 'unconfirmed'].includes(frame.authority);
}

// Rust returns one current state per distinct changed goal, even when
// several retained events refer to it. A gap must never consume a cursor.
function complete(frame: Frame, cursor: Cursor | null, prior: Map<string, Goal>): boolean {
  const expected = new Map<string, number>();
  if (frame.reset) {
    if (frame.events.length) return false;
  } else {
    if (!cursor || frame.cursor.stream !== cursor.stream ||
        frame.cursor.seq - cursor.seq !== frame.events.length) return false;
    for (const [i, event] of frame.events.entries()) {
      if (event?.seq !== cursor.seq + i + 1 || !count(event.version)) return false;
      expected.set(event.goal, Math.max(expected.get(event.goal) ?? 0, event.version));
    }
  }
  const ids = new Set<string>();
  for (const goal of frame.goals) {
    if (!goal || typeof goal.id !== 'string' || !goal.id || ids.has(goal.id) ||
        !count(goal.version) || !count(goal.revision) || !count(goal.control_version) ||
        !Array.isArray(goal.prompts) || goal.prompts.some(p =>
          !p || typeof p.id !== 'string' || !p.id || typeof p.question !== 'string' ||
          !count(p.criterion) || (p.expires_ms !== null && !count(p.expires_ms)))) return false;
    if (!frame.reset) {
      const version = expected.get(goal.id);
      const last = prior.get(goal.id);
      if (version === undefined || goal.version < version ||
          (last && (goal.version < last.version || goal.revision < last.revision))) return false;
      expected.delete(goal.id);
    }
    ids.add(goal.id);
  }
  return expected.size === 0;
}

export function createGoalSync(
  read: (after: Cursor | null, signal: AbortSignal) => Promise<Frame>,
  publish: (snapshot: View) => void,
  onError: () => void,
  timeoutMs = 15_000,
): { refresh: () => Promise<void>; stop: () => void } {
  let active: AbortController | undefined;
  let stopped = false;
  let queued = false;
  let inFlight: Promise<void> | null = null;
  let cursor: Cursor | null = null;
  let goals = new Map<string, Goal>();
  let previousAccess: boolean | null = null;
  const issued = new Set<string>();

  function apply(frame: Frame): void {
    const next = frame.reset ? new Map<string, Goal>() : new Map(goals);
    for (const goal of frame.goals) next.set(goal.id, goal);

    const sorted = Array.from(next.values())
      .map(goal => ({
        ...goal,
        prompts: frame.can_control ? goal.prompts.filter(p => p.expires_ms === null || p.expires_ms > frame.now_ms) : [],
      }))
      .sort((a, b) => a.id.localeCompare(b.id));

    const fresh = new Map<string, Prompt>();
    if (frame.can_control) {
      for (const goal of sorted) {
        for (const prompt of goal.prompts) {
          if (!issued.has(prompt.id)) fresh.set(prompt.id, prompt);
        }
      }
    }

    publish({
      goals: sorted,
      newPrompts: Array.from(fresh.values()),
      authority: frame.authority,
      can_control: frame.can_control,
    });
    // A rejected publication must not consume a prompt or mutate the cache.
    for (const id of fresh.keys()) issued.add(id);
    goals = next;
    previousAccess = frame.can_control;
    cursor = frame.cursor;
  }

  async function drain(): Promise<void> {
    try {
      while (!stopped && queued) {
        queued = false;
        let frame: Frame;
        const controller = new AbortController();
        active = controller;
        const deadline = setTimeout(() => controller.abort(), timeoutMs);
        try {
          // Tauri IPC cannot be cancelled. Ignore its late response as well.
          const cancelled = new Promise<never>((_, reject) => {
            controller.signal.addEventListener('abort', () => reject(controller.signal.reason), { once: true });
          });
          frame = await Promise.race([read(cursor, controller.signal), cancelled]);
        } catch {
          if (!stopped) onError();
          continue;
        } finally {
          clearTimeout(deadline);
          active = undefined;
        }
        if (stopped) return;
        if (!hasEnvelope(frame)) {
          cursor = null;
          onError();
          continue;
        }
        if (!frame.reset && previousAccess !== null && previousAccess !== frame.can_control) {
          // Do not carry privileged fields across a reconnect with different access.
          goals.clear();
          cursor = null;
          previousAccess = null;
          // Never roll back a revocation. Read one full projection even if
          // the observer cannot render the intermediate empty view.
          queued = true;
          try {
            publish({ goals: [], newPrompts: [], authority: frame.authority, can_control: false });
          } catch {
            onError();
          }
          continue;
        }
        // A quiet heartbeat can carry a changed authority or a newly expired
        // question. Only discard a repeated event batch or an older delta.
        if (!frame.reset && cursor && frame.cursor.stream === cursor.stream &&
            (frame.cursor.seq < cursor.seq || (frame.cursor.seq === cursor.seq && frame.events.length))) continue;
        if (!complete(frame, cursor, goals)) {
          cursor = null;
          onError();
          continue;
        }
        try {
          apply(frame);
        } catch {
          onError();
        }
      }
    } finally {
      inFlight = null;
    }
  }

  function refresh(): Promise<void> {
    if (stopped) return Promise.resolve();
    queued = true;
    if (!inFlight) inFlight = Promise.resolve().then(drain);
    return inFlight;
  }

  function stop(): void {
    stopped = true;
    queued = false;
    active?.abort();
  }

  return { refresh, stop };
}
