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
  const goals = new Map<string, Goal>();
  let previousAccess: boolean | null = null;
  const issued = new Set<string>();

  function apply(frame: Frame): void {
    if (frame.reset) goals.clear();
    for (const goal of frame.goals) goals.set(goal.id, goal);

    const sorted = Array.from(goals.values())
      .map(goal => ({
        ...goal,
        prompts: frame.can_control ? goal.prompts.filter(p => p.expires_ms === null || p.expires_ms > frame.now_ms) : [],
      }))
      .sort((a, b) => a.id.localeCompare(b.id));

    const newPrompts: Prompt[] = [];
    if (frame.can_control) {
      for (const goal of sorted) {
        for (const prompt of goal.prompts) {
          if (issued.has(prompt.id)) continue;
          issued.add(prompt.id);
          newPrompts.push(prompt);
        }
      }
    }

    publish({
      goals: sorted,
      newPrompts,
      authority: frame.authority,
      can_control: frame.can_control,
    });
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
          if (!frame?.cursor || !Array.isArray(frame.events) || !Array.isArray(frame.goals)) {
            throw new Error('Invalid goal frame');
          }
        } catch {
          if (!stopped) onError();
          continue;
        } finally {
          clearTimeout(deadline);
          active = undefined;
        }
        if (stopped) return;
        if (!frame.reset && previousAccess !== null && previousAccess !== frame.can_control) {
          // Do not carry privileged fields across a reconnect with different access.
          goals.clear();
          cursor = null;
          previousAccess = null;
          publish({ goals: [], newPrompts: [], authority: frame.authority, can_control: false });
          queued = true;
          continue;
        }
        // A quiet heartbeat can carry a changed authority or a newly expired
        // question. Only discard a repeated event batch or an older delta.
        if (!frame.reset && cursor && frame.cursor.stream === cursor.stream &&
            (frame.cursor.seq < cursor.seq || (frame.cursor.seq === cursor.seq && frame.events.length))) continue;
        if (!frame.reset && (!cursor || frame.cursor.stream !== cursor.stream ||
            frame.cursor.seq - cursor.seq !== frame.events.length ||
            frame.events.some((event, i) => event.seq !== cursor!.seq + i + 1))) {
          cursor = null;
          onError();
          continue;
        }
        previousAccess = frame.can_control;
        apply(frame);
        cursor = frame.cursor;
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
