import { ArtifactPicker } from "./ArtifactPicker";
import { useEffect, useState } from "react";
import { z } from "zod";
import { api, type Mutation } from "./api";
import { useAccess } from "./access";
import type { Snapshot } from "./contracts";
import { Seats } from "./Seats";
import { skipLabels } from "./waiting-model";

const previewSchema = z.object({
  preview_token: z.string(),
  remote: z.object({ phase: z.string(), revision: z.number() }),
  desktop: z.object({
    targets: z.array(
      z.object({
        seat_id: z.string(),
        room_name: z.string(),
        number: z.number(),
        status: z.string(),
      }),
    ),
  }),
});
const jobsSchema = z.object({
  pending: z.array(z.object({ remote: z.string(), seat: z.string() })),
  jobs: z.array(
    z.object({
      id: z.string(),
      stage: z.string(),
      execute_at: z.number(),
      detail: z.string(),
      payload: z.object({
        contest_id: z.string(),
        remote_contest_id: z.string(),
        action: z.string(),
      }),
      results: z
        .object({
          armed: z.boolean().optional(),
          arm_pending: z.boolean().optional(),
          remote: z
            .union([
              z.string(),
              z
                .object({
                  phase: z.string(),
                  start_enabled: z.boolean().optional(),
                  allow_submit: z.boolean().optional(),
                  held_settings: z
                    .object({
                      start_enabled: z.boolean(),
                      allow_submit: z.boolean(),
                    })
                    .nullish(),
                })
                .passthrough(),
            ])
            .optional(),
          reports: z
            .array(
              z.object({
                device_id: z.string(),
                seat_label: z.string().nullish(),
                updated_at: z.number().optional(),
                stage: z.string(),
                report: z
                  .object({ actual: z.object({ detail: z.string() }) })
                  .nullish(),
              }),
            )
            .optional(),
        })
        .passthrough(),
    }),
  ),
});
const actions: Record<string, string> = {
  start: "开始比赛",
  pause: "暂停比赛",
  resume: "恢复比赛",
  end: "结束比赛",
};
const stages: Record<string, string> = {
  scheduled: "等待执行",
  running: "联动中",
  succeeded: "联动完成",
  failed: "需要处理",
  cancelled: "已取消",
  interrupted: "服务重启后待核对",
};
const phases: Record<string, string> = {
  scheduled: "尚未开始",
  running: "比赛中",
  paused: "已暂停",
  ended: "已结束",
  pending: "结果待核对",
};
const details: Record<string, string> = {
  target_changed_review_required: "目标、连接或身份已变化，请重新预览",
  desktop_failed_review_required: "部分桌面执行失败，请核对逐机结果",
  contest_desktop_ready: "已核对开赛桌面文件",
  contest_desktop_failed:
    "桌面准备失败，请核对文件名、资料完整性和占用。若设备身份目录有 desktop-image/pending.json，按清单核对未恢复文件",
  desktop_timeout_review_required: "桌面回执超时，请核对实际状态",
  server_restarted_review_required: "服务重启已中断安排，请重新核对并操作",
  restore_start_pending: "已停止本地调度，等待恢复评测端原设置",
  start_settings_restored: "已恢复评测端原开赛和提交设置",
  operator_cancelled: "管理员已取消安排",
  remote_connection_failed: "无法连接 DOMjudge，请核对两端状态后重试",
  remote_timeout: "DOMjudge 超时，请核对实际状态后重试",
};

export function ContestControl({
  snapshot,
  contestId,
  csrf,
  disabled,
  onMutate,
}: {
  snapshot: Snapshot;
  contestId: string;
  csrf: string;
  disabled: boolean;
  onMutate: Mutation;
}) {
  const access = useAccess();
  const [selected, setSelected] = useState<string[]>([]);
  const remoteContest =
    snapshot.roster.contests.find((c) => c.id === contestId)
      ?.remote_contest_id ?? "";
  const [pending, setPending] = useState<z.infer<typeof jobsSchema>["pending"]>(
    [],
  );
  const required = pending
    .filter((item) => item.remote === remoteContest)
    .map((item) => item.seat);
  const includesPaused = (value: string) => value !== "pause";
  const seatLabels = new Map(
    snapshot.seating.rooms.flatMap((room) =>
      room.seats.map(
        (seat) => [seat.id, `${room.name} / ${seat.number}`] as const,
      ),
    ),
  );
  const [action, setAction] = useState("pause");
  const [imageNames, setImageNames] = useState("");
  const [artifactIds, setArtifactIds] = useState<string[]>([]);
  const [at, setAt] = useState("");
  const [duration, setDuration] = useState(900);
  const [preview, setPreview] = useState<z.infer<typeof previewSchema> | null>(
    null,
  );
  const [requestId, setRequestId] = useState("");
  const [confirmed, setConfirmed] = useState(false);
  const [jobs, setJobs] = useState<z.infer<typeof jobsSchema>["jobs"]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    if (!access.allRooms) return;
    let active = true;
    let timer: ReturnType<typeof setTimeout>;
    async function refresh() {
      try {
        const value = jobsSchema.parse(
          await api(
            `contest-control?contest_id=${encodeURIComponent(contestId)}`,
          ),
        );
        if (active) {
          setJobs(value.jobs);
          setPending(value.pending);
        }
      } catch (error) {
        if (active)
          setError(error instanceof Error ? error.message : "读取失败");
      }
      if (active) timer = setTimeout(() => void refresh(), 1000);
    }
    void refresh();
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [access.allRooms, contestId]);
  function invalidate() {
    setPreview(null);
    setConfirmed(false);
  }
  async function run(operation: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await operation();
    } catch (error) {
      setError(error instanceof Error ? error.message : "操作失败");
    } finally {
      setBusy(false);
    }
  }
  const input = {
    contest_id: contestId,
    remote_contest_id: remoteContest,
    seat_ids: selected,
    action,
    execute_at: at ? Math.floor(new Date(at).getTime() / 1000) : 0,
    ...(action === "start"
      ? {
          desktop_files: {
            keep: imageNames
              .split("\n")
              .map((s) => s.trim())
              .filter(Boolean),
            artifact_ids: artifactIds,
          },
        }
      : {}),
    duration_seconds: action === "pause" ? 900 : duration,
  };
  if (!access.allRooms) return <p role="alert">比赛联动需要全场查看权限。</p>;
  return (
    <section className="panel operations-panel">
      <h2>比赛安排与联动</h2>
      <p>
        暂停会停止 DOMjudge
        计时和提交，并让所选桌面进入等待。恢复会先核对桌面解除结果，再恢复计时和提交。
      </p>
      <p>
        断线或服务重启会中断原安排，联网后需要重新预览操作。失败时先核对下方两端结果。
      </p>
      {error && <p role="alert">{error}</p>}
      <fieldset disabled={disabled || busy || !access.manage}>
        <p>
          本场绑定的 DOMjudge 比赛：{remoteContest || "未绑定"} ·{" "}
          <a href="#/domjudge">核对比赛绑定</a>
        </p>
        <label>
          操作
          <select
            value={action}
            onChange={(event) => {
              setAction(event.target.value);
              if (includesPaused(event.target.value) && required.length)
                setSelected(required);
              invalidate();
            }}
          >
            {Object.entries(actions).map(([value, label]) => (
              <option key={value} value={value}>
                {label}
              </option>
            ))}
          </select>
        </label>
        <label>
          安排时间（留空立即执行）
          <input
            type="datetime-local"
            value={at}
            onChange={(event) => {
              setAt(event.target.value);
              invalidate();
            }}
          />
        </label>
        {action === "start" && (
          <fieldset>
            <legend>开赛桌面文件</legend>
            <label>
              保留的镜像桌面项目（每行一个完整名称，含扩展名）
              <textarea
                value={imageNames}
                placeholder="例如：Dev-C++.lnk"
                onChange={(e) => {
                  setImageNames(e.target.value);
                  invalidate();
                }}
              />
            </label>
            <p>
              在<a href="#/distribution">文件分发</a>
              中上传资料后，在这里勾选要放到桌面的文件。开赛时客户端会下载并校验所选资料。
            </p>
            <ArtifactPicker
              multiple
              selected={artifactIds}
              onSelect={(ids) => {
                setArtifactIds(ids);
                invalidate();
              }}
            />
            <p>
              开赛后桌面只显示清单内的文件和入口。留空表示清空桌面上的文件项目。
            </p>
          </fieldset>
        )}
        {action === "pause" ? (
          <p>暂停持续至明确恢复，断线退出控制。</p>
        ) : (
          <label>
            桌面等待有效秒数
            <input
              type="number"
              min={30}
              max={3600}
              value={duration}
              onChange={(event) => {
                setDuration(Number(event.target.value));
                invalidate();
              }}
            />
          </label>
        )}
        {includesPaused(action) && required.length > 0 && (
          <p>
            本次范围必须包括 {required.length} 个暂停座位，尚缺{" "}
            {required.filter((id) => !selected.includes(id)).length} 个。{" "}
            <button
              title={required.map((id) => seatLabels.get(id) ?? id).join("、")}
              onClick={() => {
                setSelected([...new Set([...selected, ...required])]);
                invalidate();
              }}
            >
              加入全部待恢复座位
            </button>
          </p>
        )}
        <Seats
          contest={snapshot.roster.contests.find(
            (contest) => contest.id === contestId,
          )}
          csrf={csrf}
          disabled={disabled || busy}
          onMutate={onMutate}
          targetMode
          snapshot={snapshot}
          selected={selected}
          onSelect={(ids) => {
            setSelected(ids);
            invalidate();
          }}
        >
          {false}
        </Seats>
        <button
          disabled={
            !contestId ||
            !remoteContest ||
            selected.length === 0 ||
            (includesPaused(action) &&
              required.some((id) => !selected.includes(id)))
          }
          onClick={() =>
            void run(async () => {
              invalidate();
              const id = crypto.randomUUID();
              setRequestId(id);
              setPreview(
                previewSchema.parse(
                  await api(
                    "contest-control/preview",
                    { ...input, request_id: id },
                    csrf,
                  ),
                ),
              );
            })
          }
        >
          预览比赛与桌面
        </button>
        {preview && (
          <>
            <p>
              DOMjudge 当前
              {phases[preview.remote.phase] ?? preview.remote.phase}，版本{" "}
              {preview.remote.revision}。
              {action === "start" &&
                (preview.remote.phase === "scheduled"
                  ? "将先关闭评测端自动开赛与提交，全部所选桌面就绪后再开赛。"
                  : "评测端已开赛，核对选手桌面期间比赛继续计时。")}
            </p>
            <table>
              <thead>
                <tr>
                  <th>座位</th>
                  <th>状态</th>
                </tr>
              </thead>
              <tbody>
                {preview.desktop.targets.map((target) => (
                  <tr key={target.seat_id}>
                    <td>
                      {target.room_name} / {target.number}
                    </td>
                    <td>
                      {target.status === "ready"
                        ? "可执行"
                        : ((skipLabels as Record<string, string>)[
                            target.status
                          ] ?? target.status)}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
            <label>
              <input
                type="checkbox"
                checked={confirmed}
                onChange={(event) => setConfirmed(event.target.checked)}
              />
              已核对：评测比赛 {remoteContest}{" "}
              的计时和提交对全场生效，桌面操作仅涉及预览中的{" "}
              {preview.desktop.targets.length} 个座位。
            </label>
            <button
              disabled={
                !confirmed ||
                preview.desktop.targets.some(
                  (target) => target.status !== "ready",
                )
              }
              onClick={() =>
                void run(async () => {
                  await onMutate(
                    "contest-control/commit",
                    {
                      ...input,
                      request_id: requestId,
                      preview_token: preview.preview_token,
                    },
                    "比赛联动任务已创建，请核对两端结果",
                  );
                  invalidate();
                })
              }
            >
              确认{actions[action]}
            </button>
          </>
        )}
      </fieldset>
      <h3>操作结果</h3>
      <table>
        <thead>
          <tr>
            <th>比赛与操作</th>
            <th>时间</th>
            <th>进度</th>
            <th>DOMjudge</th>
            <th>桌面</th>
            <th>处理</th>
          </tr>
        </thead>
        <tbody>
          {jobs
            .filter((job) => job.payload.contest_id === contestId)
            .map((job) => (
              <tr key={job.id}>
                <td>
                  {job.payload.remote_contest_id} /{" "}
                  {actions[job.payload.action]}
                </td>
                <td>{new Date(job.execute_at * 1000).toLocaleString()}</td>
                <td>
                  {stages[job.stage]}
                  {job.detail && <p>{details[job.detail] ?? job.detail}</p>}
                </td>
                <td>
                  {typeof job.results.remote === "object"
                    ? phases[job.results.remote.phase]
                    : (phases[job.results.remote ?? ""] ?? "尚未执行")}
                  {typeof job.results.remote === "object" &&
                    job.results.remote.held_settings && (
                      <p>
                        预置回执：自动开赛
                        {job.results.remote.start_enabled ? "开" : "关"}，提交
                        {job.results.remote.allow_submit ? "开" : "关"}
                        。恢复后自动开赛
                        {job.results.remote.held_settings.start_enabled
                          ? "开"
                          : "关"}
                        ，提交
                        {job.results.remote.held_settings.allow_submit
                          ? "开"
                          : "关"}
                        ，按评测端原定时间生效。
                      </p>
                    )}
                </td>
                <td>
                  {job.results.reports && (
                    <p>
                      已完成{" "}
                      {
                        job.results.reports.filter(
                          (r) => r.stage === "succeeded",
                        ).length
                      }{" "}
                      / {job.results.reports.length} 台
                    </p>
                  )}
                  {job.results.reports?.map((report) => (
                    <div key={report.device_id}>
                      {report.seat_label ?? report.device_id} ·{" "}
                      {(
                        {
                          pending: "等待领取",
                          accepted: "已接收",
                          executing: "执行中",
                          succeeded: "完成",
                          failed: "失败",
                          cancelled: "已取消",
                          expired: "已过期",
                        } as Record<string, string>
                      )[report.stage] ?? report.stage}{" "}
                      {report.updated_at &&
                        new Date(report.updated_at * 1000).toLocaleTimeString()}
                      {report.report &&
                        details[report.report.actual.detail] &&
                        ` · ${details[report.report.actual.detail]}`}
                    </div>
                  )) ?? "尚无回执"}
                </td>
                <td>
                  {(job.stage === "scheduled" ||
                    (["failed", "interrupted"].includes(job.stage) &&
                      (job.results.armed || job.results.arm_pending))) && (
                    <button
                      disabled={disabled || busy || !access.manage}
                      onClick={() =>
                        void run(async () => {
                          await onMutate(
                            "contest-control/cancel",
                            {
                              request_id: crypto.randomUUID(),
                              job_id: job.id,
                              restore_start: !!(
                                job.results.armed || job.results.arm_pending
                              ),
                            },
                            job.results.armed || job.results.arm_pending
                              ? "已取消安排并恢复评测端原开赛和提交设置"
                              : "比赛安排已取消",
                          );
                        })
                      }
                    >
                      {job.results.armed || job.results.arm_pending
                        ? "取消并恢复评测端原设置"
                        : "取消安排"}
                    </button>
                  )}
                </td>
              </tr>
            ))}
        </tbody>
      </table>
    </section>
  );
}
