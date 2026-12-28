import { useEffect, useRef, useState } from 'react';
import { AlertTriangle, CheckCircle2, Circle, RefreshCw, X } from 'lucide-react';
import { createGoalSync, listenGoals, wakeGoals, type View } from '../goalSync';
import { api } from '../api';
import { progressSummary, type GoalProgress } from '../goalProgress';

export function GoalProgressDialog({
  workspaceId,
  workspaceName,
  zh,
  onClose,
}: {
  workspaceId: string;
  workspaceName: string;
  zh: boolean;
  onClose: () => void;
}) {
  const T = labels(zh);
  const dlg = useRef<HTMLDialogElement>(null);
  const [data, setData] = useState<GoalProgress[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(false);
  const [tick, setTick] = useState(0);
  const [live, setLive] = useState<View | null>(null);

  useEffect(() => {
    setLive(null);
    let lastVersions: string | undefined;
    const sync = createGoalSync(
      (after, signal) => api.readGoals(workspaceId, after, signal),
      view => {
        const versions = JSON.stringify(view.goals.map(g => [g.id, g.version, g.revision]));
        if (lastVersions !== undefined && versions !== lastVersions) setTick(t => t + 1);
        lastVersions = versions;
        setLive(view);
      },
      () => setLive(current => current && ({
        authority: 'unconfirmed', goals: [], newPrompts: [], can_control: false,
      })),
    );
    const refresh = () => { void sync.refresh(); };
    const unlisten = listenGoals(workspaceId, refresh);
    // Host loss and changes from a different process need no broadcast.
    const timer = window.setInterval(refresh, 5000);
    refresh();
    return () => { sync.stop(); unlisten(); window.clearInterval(timer); };
  }, [workspaceId]);

  useEffect(() => {
    const d = dlg.current;
    if (d && !d.open) d.showModal();
    return () => d?.close();
  }, []);
  useEffect(() => {
    let alive = true;
    setLoading(true);
    setError(false);
    setData([]);
    api
      .goalProgress(workspaceId)
      .then((d) => {
        if (alive) setData(d);
      })
      .catch(() => {
        if (alive) setError(true);
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [workspaceId, tick]);

  return (
    <dialog
      ref={dlg}
      aria-labelledby="goal-progress-title"
      onCancel={(e) => {
        e.preventDefault();
        onClose();
      }}
      onClick={(e) => {
        if (e.currentTarget === e.target) onClose();
      }}
      className="m-auto w-[min(92vw,42rem)] max-w-2xl rounded-xl border border-slate-700 bg-slate-900 p-0 text-slate-100 shadow-2xl backdrop:bg-slate-950/80"
    >
      <div className="overflow-hidden rounded-xl">
        <header className="flex items-center justify-between gap-3 border-b border-slate-800 px-4 py-2.5">
          <div className="min-w-0">
            <h2 id="goal-progress-title" className="truncate text-sm font-semibold">
              {T.title}
            </h2>
            <p className="truncate text-xs text-slate-400">{workspaceName}</p>
          </div>
          <div className="flex shrink-0 items-center gap-1">
            <button
              type="button"
              onClick={() => { setTick((v) => v + 1); wakeGoals(workspaceId); }}
              disabled={loading}
              aria-label={T.refresh}
              title={T.refresh}
              className="rounded-md p-1.5 text-slate-300 hover:bg-slate-800 hover:text-white disabled:opacity-50 focus:outline-none focus:ring-2 focus:ring-sky-500"
            >
              <RefreshCw className={loading ? 'h-4 w-4 animate-spin' : 'h-4 w-4'} aria-hidden="true" />
            </button>
            <button
              type="button"
              onClick={onClose}
              aria-label={T.close}
              title={T.close}
              className="rounded-md p-1.5 text-slate-300 hover:bg-slate-800 hover:text-white focus:outline-none focus:ring-2 focus:ring-sky-500"
            >
              <X className="h-4 w-4" aria-hidden="true" />
            </button>
          </div>
        </header>
        <main className="max-h-[min(75vh,calc(100dvh-6rem))] [overflow-wrap:anywhere] overflow-y-auto p-4 text-sm">
          {live?.authority === 'unconfirmed' && (
            <p className="mb-3 rounded-md bg-amber-950/40 px-3 py-2 text-amber-200" role="status">
              {zh ? '执行主机状态未确认，正在等待核对。' : 'Execution host unconfirmed. Awaiting reconciliation.'}
            </p>
          )}
          {loading ? (
            <div role="status" className="flex items-center gap-2 py-8 text-slate-300">
              <RefreshCw className="h-4 w-4 animate-spin" aria-hidden="true" />
              {T.loading}
            </div>
          ) : error ? (
            <div
              role="alert"
              className="flex items-start gap-2 rounded-lg border border-red-900 bg-red-950/50 p-3 text-red-200"
            >
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
              <span>{T.loadError}</span>
            </div>
          ) : !data.length ? (
            <p role="status">{T.empty}</p>
          ) : (
            <div className="space-y-6">
              {data.map(goal => {
                const state = live?.goals.find(g => g.id === goal.goal_id && g.revision === goal.revision);
                return (
                  <div key={goal.goal_id}>
                    <GoalCard data={goal} T={T} />
                    {state?.prompts.map(prompt => (
                      <p key={prompt.id} className="mt-2 rounded-md bg-sky-950/50 p-2 text-sky-200">
                        {zh ? '待决定' : 'Decision pending'} · {prompt.question}
                      </p>
                    ))}
                  </div>
                );
              })}
            </div>
          )}
        </main>
      </div>
    </dialog>
  );
}

const labels = (zh: boolean) =>
  zh
    ? {
        title: '目标进度',
        refresh: '刷新',
        close: '关闭',
        loading: '正在加载…',
        loadError: '无法加载目标进度。请点击刷新重试。',
        empty: '此工作区暂无目标。',
        none: '无',
        candidate: '候选版本',
        confirmed: '已确认',
        unconfirmed: '未确认',
        lastArtifact: '最近产物',
        checks: '检查项',
        passedChecks: '项通过',
        allVerified: '全部验证通过',
        notVerified: '尚未全部验证',
        candidateUnconfirmed: '候选版本未确认',
        noEvidence: '无证据',
        evidence: '证据',
        nextAction: '下一步',
        ev: {
          candidate_sha: '候选 SHA',
          environment: '环境',
          verifier_version: '验证器版本',
          digest: '摘要',
          artifact_ref: '产物引用',
          outcome: '结果',
        },
        status: {
          passed: '已通过',
          failed: '失败',
          not_run: '未运行',
          missing: '缺失',
          stale: '过期',
          missing_artifact: '产物缺失',
          unconfirmed: '未确认',
        },
        artifact: { verified: '已验证', missing: '缺失', unconfirmed: '未确认' },
        na: {
          all_verified: '全部已验证',
          add_criteria: '添加验收标准',
          run: '运行检查',
          refresh: '刷新验证',
          fix: '修复失败项',
          supply_artifacts: '补充产物',
          confirm_artifacts: '确认产物',
        },
      }
    : {
        title: 'Goal progress',
        refresh: 'Refresh',
        close: 'Close',
        loading: 'Loading…',
        loadError: 'Could not load goal progress. Select Refresh to try again.',
        empty: 'No goals in this workspace.',
        none: 'None',
        candidate: 'Candidate',
        confirmed: 'Confirmed',
        unconfirmed: 'Unconfirmed',
        lastArtifact: 'Last artifact',
        checks: 'Checks',
        passedChecks: 'passed',
        allVerified: 'All verified',
        notVerified: 'Not all verified',
        candidateUnconfirmed: 'Candidate unconfirmed',
        noEvidence: 'No evidence',
        evidence: 'Evidence',
        nextAction: 'Next action',
        ev: {
          candidate_sha: 'Candidate SHA',
          environment: 'Environment',
          verifier_version: 'Verifier version',
          digest: 'Digest',
          artifact_ref: 'Artifact ref',
          outcome: 'Outcome',
        },
        status: {
          passed: 'Passed',
          failed: 'Failed',
          not_run: 'Not run',
          missing: 'Missing',
          stale: 'Stale',
          missing_artifact: 'Artifact missing',
          unconfirmed: 'Unconfirmed',
        },
        artifact: { verified: 'Verified', missing: 'Missing', unconfirmed: 'Unconfirmed' },
        na: {
          all_verified: 'All verified',
          add_criteria: 'Add acceptance criteria',
          run: 'Run checks',
          refresh: 'Refresh verification',
          fix: 'Fix failures',
          supply_artifacts: 'Supply artifacts',
          confirm_artifacts: 'Confirm artifacts',
        },
      };

function GoalCard({ data, T }: { data: GoalProgress; T: ReturnType<typeof labels> }) {
  const confirmed = data.candidate_confirmed;
  const { passed, success, action, criteria } = progressSummary(data);
  const naText = [T.na[action], criteria].filter(Boolean).join(' · ');
  const val = (x: string) => x || T.none;
  const statusTone = (s: string) =>
    s === 'passed'
      ? 'bg-emerald-950/60 text-emerald-300 border-emerald-800'
      : s === 'failed' || s === 'missing_artifact'
        ? 'bg-red-950/60 text-red-300 border-red-900'
        : s === 'missing' || s === 'stale' || s === 'unconfirmed'
          ? 'bg-amber-950/60 text-amber-300 border-amber-800'
          : 'bg-slate-800 text-slate-300 border-slate-700';
  return (
    <div className="space-y-4">
      <section
        className={`rounded-lg border p-3 ${success ? 'border-emerald-800 bg-emerald-950/30' : 'border-amber-900/70 bg-amber-950/25'}`}
      >
        <div className="flex items-start gap-2">
          {success ? (
            <CheckCircle2 className="mt-0.5 h-5 w-5 shrink-0 text-emerald-400" aria-hidden="true" />
          ) : (
            <AlertTriangle className="mt-0.5 h-5 w-5 shrink-0 text-amber-400" aria-hidden="true" />
          )}
          <div className="min-w-0 flex-1 space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <p className="font-medium">{data.title}</p>
              <span className={success ? 'text-emerald-300' : 'text-amber-300'}>
                {success ? T.allVerified : !confirmed ? T.candidateUnconfirmed : T.notVerified}
              </span>
            </div>
            <p className="text-xs text-slate-400">
              {passed}/{data.checks.length} {T.passedChecks}
            </p>
            <div className="grid gap-1 text-xs text-slate-300">
              <p>
                <span className="text-slate-500">{T.candidate}:</span>{' '}
                <code className="break-all rounded bg-slate-950/70 px-1 py-0.5">
                  {data.candidate_sha ?? T.none}
                </code>{' '}
                <span className={confirmed ? 'text-slate-300' : 'text-amber-300'}>
                  {confirmed ? T.confirmed : T.unconfirmed}
                </span>
              </p>
              <p>
                <span className="text-slate-500">{T.lastArtifact}:</span>{' '}
                {data.last_artifact ? T.artifact[data.last_artifact] : T.none}
                {data.last_artifact_ref && (
                  <>
                    {' '}
                    ·{' '}
                    <code className="break-all rounded bg-slate-950/70 px-1 py-0.5">
                      {data.last_artifact_ref}
                    </code>
                  </>
                )}
              </p>
            </div>
          </div>
        </div>
      </section>
      <section>
        <h3 className="mb-2 text-xs font-semibold uppercase tracking-wide text-slate-400">{T.checks}</h3>
        <ul className="space-y-2">
          {data.checks.map((c) => {
            const ev = c.evidence;
            const st = c.status;
            return (
              <li
                key={`${c.index}-${c.name}`}
                className="rounded-lg border border-slate-800 bg-slate-950/40 p-3"
              >
                <div className="flex items-start justify-between gap-2">
                  <p className="min-w-0 break-words font-medium">
                    <span className="mr-1.5 text-slate-500">#{c.index + 1}</span>
                    {c.name}
                  </p>
                  <span className={`shrink-0 rounded-full border px-2 py-0.5 text-xs ${statusTone(st)}`}>
                    {T.status[st]}
                  </span>
                </div>
                {ev?.reason && <p className="mt-1 text-xs text-slate-300">{ev.reason}</p>}
                {ev ? (
                  <details className="mt-2 text-xs text-slate-300">
                    <summary className="cursor-pointer select-none text-slate-400 focus:outline-none focus:ring-2 focus:ring-sky-500">
                      {T.evidence}
                    </summary>
                    <dl className="mt-2 grid grid-cols-[8.5rem_minmax(0,1fr)] gap-x-2 gap-y-1">
                      <dt className="text-slate-500">{T.ev.candidate_sha}</dt>
                      <dd className="break-all">{val(ev.candidate_sha)}</dd>
                      <dt className="text-slate-500">{T.ev.environment}</dt>
                      <dd className="break-all">{val(ev.environment)}</dd>
                      <dt className="text-slate-500">{T.ev.verifier_version}</dt>
                      <dd className="break-all">{val(ev.verifier_version)}</dd>
                      <dt className="text-slate-500">{T.ev.digest}</dt>
                      <dd className="break-all">{val(ev.digest)}</dd>
                      <dt className="text-slate-500">{T.ev.artifact_ref}</dt>
                      <dd className="break-all">{val(ev.artifact_ref)}</dd>
                      <dt className="text-slate-500">{T.ev.outcome}</dt>
                      <dd className="break-all">
                        {ev.outcome === 'Passed'
                          ? T.status.passed
                          : ev.outcome === 'Failed'
                            ? T.status.failed
                            : T.status.not_run}
                      </dd>
                    </dl>
                  </details>
                ) : (
                  <p className="mt-2 flex items-center gap-1.5 text-xs text-slate-500">
                    <Circle className="h-3 w-3" aria-hidden="true" />
                    {T.noEvidence}
                  </p>
                )}
              </li>
            );
          })}
        </ul>
      </section>
      <section
        className={`rounded-lg border p-3 ${success ? 'border-emerald-800 bg-emerald-950/25' : 'border-amber-900/70 bg-amber-950/25'}`}
      >
        <h3
          className={`text-xs font-semibold uppercase tracking-wide ${success ? 'text-emerald-300' : 'text-amber-300'}`}
        >
          {T.nextAction}
        </h3>
        <p className="mt-1 text-slate-100">{naText}</p>
      </section>
    </div>
  );
}
