import { useEffect, useMemo, useState } from "react";
import { fmtBytes, fmtSpeed, localVideoUrl, platform } from "../api";
import type { DownloadTask } from "../types";
import { useDownloads } from "../downloads";
import { useStore } from "../store";
import { Empty, Img, Modal } from "../components/ui";
import {
  IBack, ICheck, IClose, IDownload, IFolder, IPauseF, IPlayF, IRefresh, ISettings, IShare, ITrash,
} from "../icons";

type Filter = "all" | "active" | "done";

function statusMeta(t: DownloadTask): { label: string; color: string } {
  switch (t.status) {
    case "queued": return { label: "排队中", color: "text-mut" };
    case "downloading": return { label: `${Math.round(t.progress)}%`, color: "text-primary" };
    case "muxing": return { label: "封装 MP4…", color: "text-primary" };
    case "paused": return { label: "已暂停", color: "text-amber" };
    case "done": return { label: "已完成", color: "text-mint" };
    case "error": return { label: "下载失败", color: "text-danger" };
  }
}

export default function Downloads({ onBack, wide }: { onBack: () => void; wide: boolean }) {
  const { toast } = useStore();
  const {
    tasks, config, activeCount, doneCount,
    pause, resume, pauseAll, resumeAll, remove, clearDone, setConfig, openFolder, exportToGallery,
  } = useDownloads();

  const [filter, setFilter] = useState<Filter>("all");
  const [playing, setPlaying] = useState<DownloadTask | null>(null);
  const [delTarget, setDelTarget] = useState<DownloadTask | null>(null);
  const [delWithFile, setDelWithFile] = useState(true);
  const [cfgOpen, setCfgOpen] = useState(false);
  const [dirDraft, setDirDraft] = useState("");
  const [concDraft, setConcDraft] = useState(2);

  useEffect(() => {
    if (cfgOpen && config) {
      setDirDraft(config.save_dir);
      setConcDraft(config.max_concurrent);
    }
  }, [cfgOpen, config]);

  const list = useMemo(() => {
    if (filter === "active") return tasks.filter((t) => t.status !== "done");
    if (filter === "done") return tasks.filter((t) => t.status === "done");
    return tasks;
  }, [tasks, filter]);

  const unfinishedCount = tasks.length - doneCount;
  const hasPausedOrErr = tasks.some((t) => t.status === "paused" || t.status === "error");
  const totalDoneBytes = useMemo(
    () => tasks.filter((t) => t.status === "done").reduce((sum, t) => sum + (t.total_bytes || t.downloaded_bytes || 0), 0),
    [tasks],
  );

  const openAndroidSystem = (t: DownloadTask, mode: "open" | "share") => {
    const uri = t.exported_uri;
    if (!uri) {
      void exportToGallery(t, false);
      return;
    }
    try {
      const raw = mode === "open"
        ? window.HGAndroid?.openVideo(uri)
        : window.HGAndroid?.shareVideo(uri);
      if (raw) {
        const res = JSON.parse(raw) as { ok: boolean; error?: string };
        if (!res.ok) toast(res.error || "操作失败", "info");
      }
    } catch {
      toast("调用系统应用失败", "info");
    }
  };

  return (
    <div className="absolute inset-0 bg-bg flex flex-col">
      {/* 头部 */}
      <div className="shrink-0 relative overflow-hidden bg-s1" style={{ paddingTop: "var(--sat, 0px)" }}>
        <div className="absolute inset-0 pointer-events-none"
          style={{ background: "radial-gradient(90% 120% at 100% 0%, var(--p-pc) 0%, transparent 60%)", opacity: 0.32 }} />
        <div className="relative px-3 pt-2 pb-4">
          <div className="flex items-center gap-2">
            <button onClick={onBack} aria-label="返回"
              className="w-10 h-10 rounded-full flex items-center justify-center text-on hover:bg-s3 pressable">
              <IBack size={20} />
            </button>
            <div className="ml-auto flex items-center gap-1.5">
              {platform !== "android" && (
                <button onClick={() => void openFolder()}
                  className="h-8 px-3 rounded-full bg-s3 text-[11.5px] text-on/85 flex items-center gap-1.5 pressable">
                  <IFolder size={14} />打开目录
                </button>
              )}
              <button onClick={() => setCfgOpen(true)} aria-label="下载设置"
                className="w-8 h-8 rounded-full bg-s3 flex items-center justify-center text-mut pressable">
                <ISettings size={15} />
              </button>
            </div>
          </div>

          <div className="px-2 mt-1 flex items-end justify-between gap-2">
            <div>
              <div className="flex items-center gap-2">
                <span className="w-9 h-9 rounded-(--r-sm) bg-pc text-on-pc flex items-center justify-center">
                  <IDownload size={19} strokeWidth={1.9} />
                </span>
                <span className="text-[24px] font-bold tracking-wide text-on">下载管理</span>
              </div>
              <div className="text-[11px] text-mut mt-1">
                进行中 {activeCount} · 已完成 {doneCount}
                {totalDoneBytes > 0 ? ` · 共 ${fmtBytes(totalDoneBytes)}` : ""}
              </div>
            </div>
          </div>
        </div>
      </div>

      {/* 主体 */}
      <div className="flex-1 scroll-y px-4 pt-3 pb-10">
        <div className={wide ? "max-w-[780px] mx-auto" : ""}>
          {/* 保存位置提示条 */}
          <div className="rounded-(--r-md) bg-s2 px-3.5 py-2.5 flex items-center gap-2.5 text-[11px] text-mut">
            <IFolder size={15} className="text-primary shrink-0" />
            <span className="truncate flex-1">
              {platform === "android"
                ? "保存位置：系统相册 / Movies/HGhub（下载完自动写入相册，支持离线播放）"
                : `保存位置：${config?.save_dir || "默认下载目录"}`}
            </span>
            <span className="shrink-0 text-[10.5px] text-dim">并发 {config?.max_concurrent || 2}</span>
          </div>

          {/* 分栏 + 批量操作 */}
          <div className="flex items-center gap-2 mt-3 flex-wrap">
            <div className="flex bg-s3 rounded-(--r-ctl) p-1 flex-1 min-w-[220px]">
              {([
                ["all", `全部 (${tasks.length})`],
                ["active", `下载中 (${unfinishedCount})`],
                ["done", `已完成 (${doneCount})`],
              ] as const).map(([k, l]) => (
                <button key={k} onClick={() => setFilter(k)}
                  className={`flex-1 h-8 rounded-(--r-ctl) text-[11.5px] font-semibold pressable ${filter === k ? "text-on-sec" : "text-mut"}`}
                  style={filter === k ? { background: "var(--p-sec)", color: "var(--p-primary)" } : undefined}>
                  {l}
                </button>
              ))}
            </div>

            {activeCount > 0 && (
              <button onClick={() => void pauseAll()}
                className="h-9 px-3 rounded-(--r-ctl) bg-s3 text-[11.5px] text-on/85 pressable">
                全部暂停
              </button>
            )}
            {hasPausedOrErr && (
              <button onClick={() => void resumeAll()}
                className="h-9 px-3 rounded-(--r-ctl) bg-primary text-[11.5px] font-semibold text-on-primary pressable">
                全部继续
              </button>
            )}
            {doneCount > 0 && filter === "done" && (
              <button onClick={() => void clearDone(false)}
                className="h-9 px-3 rounded-(--r-ctl) bg-s3 text-[11.5px] text-mut pressable">
                清空记录
              </button>
            )}
          </div>

          {/* 列表 */}
          <div className="mt-3 flex flex-col gap-2.5">
            {list.length ? list.map((t) => {
              const st = statusMeta(t);
              const pct = Math.max(0, Math.min(100, t.progress || 0));
              const speed = fmtSpeed(t.speed_bps);
              return (
                <div key={t.id} className="rounded-(--r-md) bg-s1 p-3 elev-1 flex gap-3 items-start">
                  {/* 封面 */}
                  <button
                    onClick={() => { if (t.status === "done") setPlaying(t); }}
                    className={`relative w-[64px] shrink-0 rounded-(--r-sm) overflow-hidden bg-s3 ${t.status === "done" ? "pressable" : ""}`}
                    style={{ aspectRatio: "3 / 4" }}>
                    <Img src={t.cover} />
                    {t.status === "done" && (
                      <div className="absolute inset-0 bg-black/30 flex items-center justify-center">
                        <span className="w-7 h-7 rounded-full bg-black/60 flex items-center justify-center text-white">
                          <IPlayF size={13} className="ml-0.5" />
                        </span>
                      </div>
                    )}
                    <span className="absolute top-1 left-1 px-1 py-0.5 rounded bg-black/70 text-[9px] font-semibold text-white leading-none">
                      {t.file_path.toLowerCase().endsWith(".ts") ? "TS" : "MP4"}
                    </span>
                  </button>

                  {/* 信息 + 进度 + 按钮 */}
                  <div className="flex-1 min-w-0">
                    <div className="flex items-start gap-2">
                      <div className="flex-1 min-w-0">
                        <div className="text-[13px] font-bold text-on truncate">{t.title || `视频 #${t.video_id}`}</div>
                        <div className="flex items-center gap-2 mt-0.5 text-[11px]">
                          <span className="text-mut">{t.ep_title}</span>
                          <span className={`font-semibold tabular-nums ${st.color}`}>{st.label}</span>
                          {t.status === "downloading" && speed && (
                            <span className="text-dim tabular-nums">{speed}</span>
                          )}
                        </div>
                      </div>
                      <button onClick={() => { setDelTarget(t); setDelWithFile(true); }} aria-label="删除"
                        className="w-7 h-7 rounded-full bg-s3/80 flex items-center justify-center text-mut hover:text-danger pressable shrink-0">
                        <ITrash size={13} />
                      </button>
                    </div>

                    {/* 进度条（未完成时展示） */}
                    {t.status !== "done" && (
                      <div className="mt-2">
                        <div className="h-1.5 rounded-full bg-s3 overflow-hidden">
                          <div className="h-full rounded-full transition-all duration-200"
                            style={{
                              width: `${pct}%`,
                              background: t.status === "error" ? "var(--p-danger, #ef4444)" : "var(--p-primary)",
                            }} />
                        </div>
                        <div className="mt-1 flex items-center justify-between text-[10.5px] text-dim tabular-nums">
                          <span>
                            {t.total_segs > 0
                              ? `${t.done_segs} / ${t.total_segs} 分片`
                              : t.status === "queued" ? "等待调度…" : "准备解析…"}
                            {t.downloaded_bytes > 0 ? ` · ${fmtBytes(t.downloaded_bytes)}` : ""}
                          </span>
                          {t.status === "paused" && <span>断点已保存</span>}
                        </div>
                        {t.status === "error" && t.error && (
                          <div className="mt-1 text-[10.5px] text-danger break-all leading-snug">{t.error}</div>
                        )}
                      </div>
                    )}

                    {/* 已完成路径信息 */}
                    {t.status === "done" && (
                      <div className="mt-1.5 text-[10.5px] text-dim truncate">
                        {fmtBytes(t.total_bytes || t.downloaded_bytes)}
                        {platform === "android"
                          ? (t.exported_path ? ` · 已入相册 ${t.exported_path}` : " · 已保存在应用内（可点导出相册）")
                          : (t.file_path ? ` · ${t.file_path}` : "")}
                      </div>
                    )}

                    {/* 操作按钮 */}
                    <div className="flex items-center gap-2 mt-2.5 flex-wrap">
                      {(t.status === "downloading" || t.status === "queued") && (
                        <button onClick={() => void pause(t.id)}
                          className="h-7 px-3 rounded-(--r-sm) bg-s3 text-[11px] text-on/85 flex items-center gap-1 pressable">
                          <IPauseF size={11} />暂停
                        </button>
                      )}
                      {(t.status === "paused" || t.status === "error") && (
                        <button onClick={() => void resume(t.id)}
                          className="h-7 px-3 rounded-(--r-sm) bg-primary text-[11px] font-semibold text-on-primary flex items-center gap-1 pressable">
                          {t.status === "error" ? <IRefresh size={12} /> : <IPlayF size={11} />}
                          {t.status === "error" ? "重试（续传）" : "继续下载"}
                        </button>
                      )}
                      {t.status === "done" && (
                        <>
                          <button onClick={() => setPlaying(t)}
                            className="h-7 px-3 rounded-(--r-sm) bg-primary text-[11px] font-semibold text-on-primary flex items-center gap-1 pressable">
                            <IPlayF size={11} />离线播放
                          </button>
                          {platform !== "android" ? (
                            <button onClick={() => void openFolder(t.file_path)}
                              className="h-7 px-3 rounded-(--r-sm) bg-s3 text-[11px] text-on/85 flex items-center gap-1 pressable">
                              <IFolder size={12} />打开位置
                            </button>
                          ) : (
                            <>
                              {t.exported_uri ? (
                                <>
                                  <button onClick={() => openAndroidSystem(t, "open")}
                                    className="h-7 px-2.5 rounded-(--r-sm) bg-s3 text-[11px] text-on/85 flex items-center gap-1 pressable">
                                    <ICheck size={12} className="text-mint" />系统打开
                                  </button>
                                  <button onClick={() => openAndroidSystem(t, "share")}
                                    className="h-7 px-2.5 rounded-(--r-sm) bg-s3 text-[11px] text-on/85 flex items-center gap-1 pressable">
                                    <IShare size={12} />分享
                                  </button>
                                </>
                              ) : (
                                <button onClick={() => void exportToGallery(t, false)}
                                  className="h-7 px-2.5 rounded-(--r-sm) bg-s3 text-[11px] text-on/85 flex items-center gap-1 pressable">
                                  <IDownload size={12} />导出到相册
                                </button>
                              )}
                            </>
                          )}
                        </>
                      )}
                    </div>
                  </div>
                </div>
              );
            }) : (
              <Empty
                icon={<IDownload size={24} />}
                title={filter === "done" ? "还没有下载完成的视频" : filter === "active" ? "当前没有进行中的任务" : "还没有下载记录"}
                sub="在刷剧页右侧点「下载」，或在选集里点「批量下载」即可一键保存 MP4"
              />
            )}
          </div>
        </div>
      </div>

      {/* 离线播放弹窗 */}
      <Modal open={!!playing} onClose={() => setPlaying(null)} width={760}>
        {playing && (
          <div className="flex flex-col bg-black">
            <div className="flex items-center gap-2 px-4 py-2.5 bg-s1 border-b border-s3">
              <div className="flex-1 min-w-0">
                <div className="text-[13px] font-bold text-on truncate">{playing.title}</div>
                <div className="text-[10.5px] text-mut">{playing.ep_title} · 离线本地播放</div>
              </div>
              <button onClick={() => setPlaying(null)} aria-label="关闭"
                className="w-8 h-8 rounded-full bg-s3 flex items-center justify-center text-mut pressable">
                <IClose size={15} />
              </button>
            </div>
            <div className="w-full bg-black flex items-center justify-center" style={{ maxHeight: "72vh" }}>
              <video
                key={playing.id}
                src={localVideoUrl(playing.id)}
                controls
                autoPlay
                playsInline
                className="w-full max-h-[72vh] object-contain bg-black"
              />
            </div>
          </div>
        )}
      </Modal>

      {/* 删除确认弹窗 */}
      <Modal open={!!delTarget} onClose={() => setDelTarget(null)} width={340}>
        {delTarget && (
          <div className="p-5">
            <div className="text-[14.5px] font-bold text-on">移除下载任务</div>
            <p className="text-[12px] text-mut mt-2 leading-relaxed">
              确定移除「{delTarget.title} · {delTarget.ep_title}」？
            </p>
            {delTarget.status === "done" && (
              <label className="mt-3 flex items-center gap-2 text-[12px] text-on/85 cursor-pointer select-none">
                <input type="checkbox" checked={delWithFile} onChange={(e) => setDelWithFile(e.target.checked)}
                  className="accent-(--p-primary)" />
                同时删除已保存的本地视频文件
              </label>
            )}
            <div className="flex gap-2 mt-5">
              <button onClick={() => setDelTarget(null)}
                className="flex-1 h-9 rounded-(--r-ctl) bg-s3 text-[12.5px] text-on/80 pressable">取消</button>
              <button onClick={() => {
                const target = delTarget;
                setDelTarget(null);
                void remove(target.id, target.status === "done" ? delWithFile : true);
              }} className="flex-1 h-9 rounded-(--r-ctl) bg-danger text-[12.5px] font-semibold text-white pressable"
                style={{ background: "var(--p-danger, #ef4444)" }}>
                确定移除
              </button>
            </div>
          </div>
        )}
      </Modal>

      {/* 下载设置弹窗 */}
      <Modal open={cfgOpen} onClose={() => setCfgOpen(false)} width={400}>
        <div className="p-5">
          <div className="flex items-center justify-between">
            <div className="text-[15px] font-bold text-on">下载设置</div>
            <button onClick={() => setCfgOpen(false)} aria-label="关闭"
              className="w-7 h-7 rounded-full bg-s3 flex items-center justify-center text-mut pressable">
              <IClose size={13} />
            </button>
          </div>

          {platform !== "android" && (
            <div className="mt-4">
              <div className="text-[11.5px] font-semibold text-mut mb-1.5">本地保存目录</div>
              <input
                value={dirDraft}
                onChange={(e) => setDirDraft(e.target.value)}
                placeholder="例如 E:\AI视频成品\HGhub"
                className="w-full h-9 rounded-(--r-sm) bg-s3 px-3 text-[12px] text-on outline-none focus:ring-1 focus:ring-primary"
              />
              <div className="text-[10.5px] text-dim mt-1">目录不存在时会自动创建，新完成的视频将保存到此处。</div>
            </div>
          )}

          <div className="mt-4">
            <div className="text-[11.5px] font-semibold text-mut mb-1.5">同时下载任务数</div>
            <div className="grid grid-cols-4 gap-2">
              {[1, 2, 3, 4].map((n) => (
                <button key={n} onClick={() => setConcDraft(n)}
                  className={`h-9 rounded-(--r-sm) text-[12px] font-semibold pressable ${concDraft === n ? "bg-primary text-on-primary" : "bg-s3 text-on/80"}`}>
                  {n} 集
                </button>
              ))}
            </div>
          </div>

          <div className="flex gap-2 mt-5">
            <button onClick={() => setCfgOpen(false)}
              className="flex-1 h-9 rounded-(--r-ctl) bg-s3 text-[12.5px] text-on/80 pressable">取消</button>
            <button onClick={async () => {
              await setConfig(platform !== "android" ? dirDraft : null, concDraft);
              setCfgOpen(false);
            }} className="flex-1 h-9 rounded-(--r-ctl) bg-primary text-[12.5px] font-semibold text-on-primary pressable">
              保存设置
            </button>
          </div>
        </div>
      </Modal>
    </div>
  );
}
