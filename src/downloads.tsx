import React, { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api, platform } from "./api";
import type { DownloadConfig, DownloadTask, EnqueueItem } from "./types";
import { useStore } from "./store";

type DownloadStore = {
  tasks: DownloadTask[];
  config: DownloadConfig | null;
  activeCount: number;
  doneCount: number;
  taskFor: (kind: "video" | "post", videoId: number, ep: number) => DownloadTask | undefined;
  refresh: () => Promise<void>;
  enqueueOne: (item: EnqueueItem) => Promise<void>;
  enqueueBatch: (items: EnqueueItem[]) => Promise<void>;
  pause: (id: string) => Promise<void>;
  resume: (id: string) => Promise<void>;
  pauseAll: () => Promise<void>;
  resumeAll: () => Promise<void>;
  remove: (id: string, deleteFile: boolean) => Promise<void>;
  clearDone: (deleteFiles: boolean) => Promise<void>;
  setConfig: (saveDir?: string | null, maxConcurrent?: number | null) => Promise<void>;
  openFolder: (path?: string) => Promise<void>;
  exportToGallery: (task: DownloadTask, silent?: boolean) => Promise<boolean>;
};

const Ctx = createContext<DownloadStore>(null as unknown as DownloadStore);
export const useDownloads = () => useContext(Ctx);

export function taskIdOf(kind: "video" | "post", videoId: number, ep: number): string {
  return kind === "post" ? `post_${videoId}` : `video_${videoId}_ep${Math.max(1, ep)}`;
}

export function DownloadProvider({ children }: { children: React.ReactNode }) {
  const { toast } = useStore();
  const [tasks, setTasks] = useState<DownloadTask[]>([]);
  const [config, setConfigState] = useState<DownloadConfig | null>(null);
  const exportingRef = useRef<Set<string>>(new Set());

  const refresh = useCallback(async () => {
    try {
      const [list, cfg] = await Promise.all([api.dlList(), api.dlConfig()]);
      setTasks(list || []);
      setConfigState(cfg || null);
    } catch {
      /* 浏览器预览模式忽略 */
    }
  }, []);

  useEffect(() => {
    void refresh();
    let disposed = false;
    const unsubs: (() => void)[] = [];

    listen<DownloadTask[]>("dl:list", (e) => {
      if (!disposed && Array.isArray(e.payload)) setTasks(e.payload);
    }).then((u) => { if (disposed) u(); else unsubs.push(u); }).catch(() => {});

    listen<DownloadTask>("dl:update", (e) => {
      if (disposed || !e.payload?.id) return;
      const item = e.payload;
      setTasks((prev) => {
        const idx = prev.findIndex((t) => t.id === item.id);
        if (idx === -1) return [item, ...prev];
        const next = prev.slice();
        next[idx] = item;
        return next;
      });
    }).then((u) => { if (disposed) u(); else unsubs.push(u); }).catch(() => {});

    return () => {
      disposed = true;
      unsubs.forEach((u) => u());
    };
  }, [refresh]);

  /* Android 导出到系统相册 Movies/HGhub */
  const exportToGallery = useCallback(async (task: DownloadTask, silent = false): Promise<boolean> => {
    if (platform !== "android" || !window.HGAndroid?.isAvailable?.()) {
      if (!silent) toast("当前环境不支持直接导出系统相册", "info");
      return false;
    }
    if (!task.file_path) return false;
    if (exportingRef.current.has(task.id)) return false;
    exportingRef.current.add(task.id);
    try {
      const ext = task.file_path.toLowerCase().endsWith(".ts") ? ".ts" : ".mp4";
      const baseName = task.kind === "post" ? task.title : `${task.title} - ${task.ep_title}`;
      const raw = window.HGAndroid.exportVideo(task.file_path, `${baseName}${ext}`);
      const res = JSON.parse(raw) as { ok: boolean; path?: string; uri?: string; error?: string };
      if (res.ok && res.path) {
        await api.dlMarkExported(task.id, res.path, res.uri || "");
        if (!silent) toast(`已保存到相册 ${res.path}`, "ok");
        return true;
      }
      if (!silent) toast(res.error || "导出相册失败", "info");
      return false;
    } catch (e) {
      if (!silent) toast((e as Error).message || "导出相册失败", "info");
      return false;
    } finally {
      exportingRef.current.delete(task.id);
    }
  }, [toast]);

  /* Android 上任务刚完成时，自动同步写入系统相册 Movies/HGhub */
  useEffect(() => {
    if (platform !== "android" || !window.HGAndroid?.isAvailable?.()) return;
    const need = tasks.filter((t) => t.status === "done" && t.file_path && !t.exported_uri && !exportingRef.current.has(t.id));
    if (!need.length) return;
    need.forEach((t) => {
      void exportToGallery(t, true).then((ok) => {
        if (ok) toast(`「${t.title}」已保存到系统相册`, "ok");
      });
    });
  }, [tasks, exportToGallery, toast]);

  const byId = useMemo(() => {
    const m = new Map<string, DownloadTask>();
    for (const t of tasks) m.set(t.id, t);
    return m;
  }, [tasks]);

  const taskFor = useCallback((kind: "video" | "post", videoId: number, ep: number) => {
    return byId.get(taskIdOf(kind, videoId, ep));
  }, [byId]);

  const activeCount = useMemo(
    () => tasks.filter((t) => t.status === "queued" || t.status === "downloading" || t.status === "muxing").length,
    [tasks],
  );
  const doneCount = useMemo(
    () => tasks.filter((t) => t.status === "done").length,
    [tasks],
  );

  const enqueueOne = useCallback(async (item: EnqueueItem) => {
    const kind = item.kind === "post" ? "post" : "video";
    const ep = kind === "post" ? 1 : (item.ep || 1);
    const prev = byId.get(taskIdOf(kind, item.video_id, ep));
    try {
      await api.dlEnqueue([item]);
      if (prev?.status === "paused" || prev?.status === "error") {
        toast("已恢复断点续传", "ok");
      } else if (prev?.status === "downloading" || prev?.status === "queued") {
        toast("已在下载队列中", "info");
      } else {
        toast("已加入下载队列", "ok");
      }
    } catch (e) {
      toast((e as Error).message || "加入下载失败", "info");
    }
  }, [byId, toast]);

  const enqueueBatch = useCallback(async (items: EnqueueItem[]) => {
    if (!items.length) return;
    try {
      await api.dlEnqueue(items);
      toast(`已将 ${items.length} 集加入下载队列`, "ok");
    } catch (e) {
      toast((e as Error).message || "批量下载失败", "info");
    }
  }, [toast]);

  const pause = useCallback(async (id: string) => {
    try { await api.dlPause(id); } catch (e) { toast((e as Error).message || "暂停失败", "info"); }
  }, [toast]);

  const resume = useCallback(async (id: string) => {
    try { await api.dlResume(id); } catch (e) { toast((e as Error).message || "继续失败", "info"); }
  }, [toast]);

  const pauseAll = useCallback(async () => {
    try { await api.dlPauseAll(); toast("已全部暂停", "info"); } catch { /* ignore */ }
  }, [toast]);

  const resumeAll = useCallback(async () => {
    try { await api.dlResumeAll(); toast("已恢复全部任务", "ok"); } catch { /* ignore */ }
  }, [toast]);

  const remove = useCallback(async (id: string, deleteFile: boolean) => {
    try {
      await api.dlRemove(id, deleteFile);
      toast(deleteFile ? "已删除任务及本地文件" : "已移除记录", "info");
    } catch (e) {
      toast((e as Error).message || "删除失败", "info");
    }
  }, [toast]);

  const clearDone = useCallback(async (deleteFiles: boolean) => {
    try {
      await api.dlClearDone(deleteFiles);
      toast(deleteFiles ? "已清空已完成及文件" : "已清空已完成记录", "info");
    } catch { /* ignore */ }
  }, [toast]);

  const setConfig = useCallback(async (saveDir?: string | null, maxConcurrent?: number | null) => {
    try {
      const next = await api.dlSetConfig(saveDir, maxConcurrent);
      setConfigState(next);
      toast("下载设置已保存", "ok");
    } catch (e) {
      toast((e as Error).message || "保存设置失败", "info");
    }
  }, [toast]);

  const openFolder = useCallback(async (path?: string) => {
    try {
      await api.dlOpenFolder(path);
    } catch (e) {
      toast((e as Error).message || "无法打开目录", "info");
    }
  }, [toast]);

  const value = useMemo<DownloadStore>(() => ({
    tasks, config, activeCount, doneCount, taskFor, refresh,
    enqueueOne, enqueueBatch, pause, resume, pauseAll, resumeAll,
    remove, clearDone, setConfig, openFolder, exportToGallery,
  }), [tasks, config, activeCount, doneCount, taskFor, refresh,
    enqueueOne, enqueueBatch, pause, resume, pauseAll, resumeAll,
    remove, clearDone, setConfig, openFolder, exportToGallery]);

  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}
