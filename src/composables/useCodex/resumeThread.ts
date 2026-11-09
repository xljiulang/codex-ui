import { invoke } from "@tauri-apps/api/core";
import { sessionLog } from "../../lib/sessionLog";
import { applyResumedSettings } from "./sessionState";
import { currentModelId, effectiveEffort } from "./settings";
import type { SessionTab } from "./types";

type ResumeSource = "open" | "send" | "model-menu";

/**
 * 恢复历史线程并把失效的旧模型设置同步回服务端。
 *
 * codex 会在 pre-sampling compact 前读取线程当前设置。仅在 turn/start 参数里
 * 传新模型，不能保证紧凑任务不会先使用 thread/resume 恢复出的旧模型，因此这里
 * 必须在标记线程已恢复前完成 thread/settings/update。
 */
export async function resumeThreadAndReconcile(
  tab: SessionTab,
  source: ResumeSource,
): Promise<unknown> {
  const threadId = tab.threadId;
  if (!threadId) throw new Error("缺少 threadId");

  const res = await invoke<unknown>("thread_resume", {
    params: { threadId },
  });
  applyResumedSettings(tab, res);

  const resumedModel =
    res && typeof res === "object"
      ? String((res as { model?: unknown }).model ?? "").trim()
      : "";
  if (resumedModel) {
    const targetModel = currentModelId(tab);
    if (resumedModel === targetModel) {
      tab.resumedThreadId = threadId;
      return res;
    }
    const targetEffort = effectiveEffort(tab) || null;
    await invoke("codex_rpc", {
      method: "thread/settings/update",
      params: {
        threadId,
        model: targetModel,
        effort: targetEffort,
      },
    });
    void sessionLog(
      "info",
      threadId,
      "thread-model-reconcile",
      `source=${source} from=${resumedModel} to=${targetModel}`,
    );
  }

  tab.resumedThreadId = threadId;
  return res;
}
