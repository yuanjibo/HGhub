import { useEffect, useRef, useState } from "react";
import { api, fmt } from "../api";
import type { Comment, CommentPage, Episode } from "../types";
import { useStore } from "../store";
import { useDownloads } from "../downloads";
import { Avatar, Empty } from "./ui";
import { ICheck, IClose, IDownload, IHeart, ISendF } from "../icons";

/* ================= 选集（含批量下载模式） ================= */
export function EpisodesPanel({ videoId, videoTitle = "", videoCover = "", episodes, current, onPick, onClose, bare = false }: {
  videoId: number; videoTitle?: string; videoCover?: string; episodes: Episode[]; current: number;
  onPick: (ep: number) => void; onClose: () => void;
  /** 嵌在双栏抽屉里时，隐藏自带的标题栏与底注 */
  bare?: boolean;
}) {
  const { push } = useStore();
  const { taskFor, enqueueBatch } = useDownloads();
  const [asc, setAsc] = useState(true);
  const [batchMode, setBatchMode] = useState(false);
  const [picked, setPicked] = useState<number[]>([]);
  const list = asc ? episodes : [...episodes].reverse();

  useEffect(() => {
    setBatchMode(false);
    setPicked([]);
  }, [videoId]);

  const togglePick = (ep: number) => {
    setPicked((prev) => (prev.includes(ep) ? prev.filter((x) => x !== ep) : [...prev, ep]));
  };

  const selectAll = () => setPicked(episodes.map((e) => e.ep_num));
  const selectUndownloaded = () => {
    setPicked(episodes.filter((e) => taskFor("video", videoId, e.ep_num)?.status !== "done").map((e) => e.ep_num));
  };

  const startBatch = async () => {
    if (!picked.length) return;
    const epMap = new Map(episodes.map((e) => [e.ep_num, e]));
    const sorted = [...picked].sort((a, b) => a - b);
    await enqueueBatch(sorted.map((ep) => ({
      kind: "video",
      video_id: videoId,
      ep,
      title: videoTitle || `视频 ${videoId}`,
      ep_title: epMap.get(ep)?.title || `第 ${ep} 集`,
      cover: videoCover,
    })));
    setBatchMode(false);
    setPicked([]);
  };

  return (
    <div className="flex flex-col h-full">
      {bare ? (
        <div className="shrink-0 flex items-center gap-2 px-4 pb-2">
          <span className="text-[10.5px] text-mut">共 {episodes.length} 集</span>
          <button onClick={() => { setBatchMode((v) => !v); setPicked([]); }}
            className={`ml-auto inline-flex items-center gap-1 text-[11px] font-semibold pressable ${batchMode ? "text-amber" : "text-primary"}`}>
            <IDownload size={12} />{batchMode ? "退出批量" : "批量下载"}
          </button>
          <button onClick={() => setAsc((v) => !v)} className="text-[11px] text-mut pressable">{asc ? "倒序" : "正序"}</button>
        </div>
      ) : (
        <div className="shrink-0 flex items-center gap-2 px-4 h-12">
          <span className="text-[13.5px] font-bold text-on">{batchMode ? "批量下载" : "选集"}</span>
          <span className="text-[10.5px] text-mut">共 {episodes.length} 集</span>
          <button onClick={() => { setBatchMode((v) => !v); setPicked([]); }}
            className={`ml-auto inline-flex items-center gap-1 h-7 px-2.5 rounded-full text-[11px] font-semibold pressable ${batchMode ? "bg-primary text-on-primary" : "bg-s3 text-primary"}`}>
            <IDownload size={12} />{batchMode ? "完成" : "批量下载"}
          </button>
          <button onClick={() => setAsc((v) => !v)} className="text-[11px] text-mut pressable">{asc ? "倒序" : "正序"}</button>
          <button onClick={onClose} aria-label="关闭" className="w-7 h-7 rounded-full bg-s3 flex items-center justify-center text-mut pressable">
            <IClose size={13} />
          </button>
        </div>
      )}

      {batchMode && (
        <div className="shrink-0 flex items-center gap-2 px-4 pb-2.5 text-[11px]">
          <button onClick={selectAll} className="h-7 px-2.5 rounded-(--r-sm) bg-s3 text-on/85 pressable">全选</button>
          <button onClick={selectUndownloaded} className="h-7 px-2.5 rounded-(--r-sm) bg-s3 text-on/85 pressable">选未下载</button>
          <button onClick={() => setPicked([])} className="h-7 px-2.5 rounded-(--r-sm) bg-s3 text-mut pressable">清空</button>
          <button onClick={() => { onClose(); push({ kind: "downloads" }); }} className="ml-auto text-primary pressable">下载管理</button>
        </div>
      )}

      <div className="flex-1 scroll-y px-4 pb-4">
        <div className="grid grid-cols-4 gap-2">
          {list.map((e) => {
            const dl = taskFor("video", videoId, e.ep_num);
            const isDone = dl?.status === "done";
            const isBusy = dl?.status === "downloading" || dl?.status === "queued" || dl?.status === "muxing";
            const selected = batchMode && picked.includes(e.ep_num);
            return (
              <button key={e.ep_num} onClick={() => (batchMode ? togglePick(e.ep_num) : onPick(e.ep_num))}
                className={`relative h-10 rounded-(--r-sm) text-[12px] font-semibold pressable ${
                  batchMode
                    ? (selected ? "bg-primary text-on-primary" : "bg-s3 text-on/80")
                    : (e.ep_num === current ? "bg-primary text-on-primary" : "bg-s3 text-on/80")
                }`}>
                <span>{e.ep_num}</span>
                {isDone && (
                  <span className="absolute top-1 right-1 text-mint" title="已下载">
                    <ICheck size={10} strokeWidth={3} />
                  </span>
                )}
                {isBusy && !isDone && (
                  <span className="absolute bottom-0.5 inset-x-1 text-[8.5px] leading-none opacity-80 tabular-nums">
                    {dl.status === "queued" ? "排队" : `${Math.round(dl.progress)}%`}
                  </span>
                )}
              </button>
            );
          })}
        </div>
        {!episodes.length && <div className="text-center text-[11.5px] text-dim py-8">暂无剧集</div>}
      </div>

      {batchMode ? (
        <div className="shrink-0 px-4 py-2.5 bg-s2/90 flex items-center gap-2 border-t border-s3">
          <span className="text-[11.5px] text-mut">已选 <b className="text-on">{picked.length}</b> 集</span>
          <button disabled={!picked.length} onClick={() => void startBatch()}
            className="ml-auto h-8 px-4 rounded-full bg-primary text-on-primary text-[12px] font-semibold pressable disabled:opacity-45">
            下载已选 ({picked.length})
          </button>
        </div>
      ) : (
        !bare && <div className="shrink-0 px-4 py-2.5 text-[10.5px] text-dim bg-s2/60">剧集 ID {videoId} · 点选切换播放 · 右上角可批量下载</div>
      )}
    </div>
  );
}

/* ================= 评论 ================= */
export function CommentsPanel({ videoId, ep, total, kind = "video", onClose }: {
  videoId: number; ep: number; total: number; kind?: "video" | "post"; onClose: () => void;
}) {
  const { user, setLoginOpen, toast } = useStore();
  const [items, setItems] = useState<Comment[]>([]);
  const [page, setPage] = useState(0);
  const [pages, setPages] = useState(1);
  const [loading, setLoading] = useState(false);
  const [text, setText] = useState("");
  const [sending, setSending] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  const load = async (p: number) => {
    setLoading(true);
    try {
      const res: CommentPage | null = kind === "post"
        ? await api.postComments(videoId, p, 20)
        : await api.comments(videoId, ep, p, 20);
      setItems((prev) => {
        const base = p === 1 ? [] : prev;
        const seen = new Set(base.map((x) => x.id));
        return [...base, ...(res?.items || []).filter((x) => !seen.has(x.id))];
      });
      setPage(p);
      setPages(res?.pagination?.pages || 1);
    } catch {
      if (p === 1) setItems([]);
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => { load(1); /* eslint-disable-next-line */ }, [videoId, ep, kind]);

  const send = async () => {
    const t = text.trim();
    if (!t) return;
    if (!user) { setLoginOpen(true); return; }
    setSending(true);
    try {
      await api.commentSend(videoId, ep, t);
      setText("");
      toast("评论已提交，审核通过后展示", "ok");
      load(1);
    } catch (e) {
      toast((e as Error).message || "评论失败", "info");
    } finally {
      setSending(false);
    }
  };

  return (
    <div className="flex flex-col h-full">
      <div className="shrink-0 flex items-center gap-2 px-4 h-12">
        <span className="text-[13.5px] font-bold text-on">评论</span>
        <span className="text-[10.5px] text-mut">{fmt(total)} · 第 {ep} 集</span>
        <button onClick={onClose} aria-label="关闭" className="ml-auto w-7 h-7 rounded-full bg-s3 flex items-center justify-center text-mut pressable">
          <IClose size={13} />
        </button>
      </div>

      <div className="flex-1 scroll-y px-4">
        {items.length ? items.map((c) => (
          <div key={c.id} className="flex gap-2.5 py-3 border-b border-s3 last:border-0">
            <Avatar size={32} name={c.nickname} hue={(c.user_id * 37) % 360} />
            <div className="flex-1 min-w-0">
              <div className="flex items-center gap-1.5">
                <span className="text-[11.5px] font-semibold text-on/90">{c.nickname}</span>
                <span className="text-[10px] text-dim">{c.time}</span>
              </div>
              <p className="text-[12.5px] text-on/80 mt-1 leading-relaxed whitespace-pre-wrap">{c.text}</p>
              <div className="flex items-center gap-3 mt-1.5 text-[10.5px] text-dim">
                <span className="flex items-center gap-1"><IHeart size={11} />{c.like_count || 0}</span>
                {c.reply_count > 0 && <span>{c.reply_count} 条回复</span>}
              </div>
            </div>
          </div>
        )) : loading ? (
          <div className="flex justify-center py-10"><div className="w-7 h-7 spinner" /></div>
        ) : (
          <Empty icon={<IHeart size={22} />} title="还没有评论" sub="来抢第一个沙发" />
        )}
        {items.length > 0 && (
          <div className="flex justify-center py-4">
            {loading ? <div className="w-5 h-5 spinner" />
              : page < pages ? (
                <button onClick={() => load(page + 1)} className="px-4 h-8 rounded-(--r-ctl) bg-s3 text-[11.5px] text-on/80 pressable">查看更多</button>
              ) : <span className="text-[10.5px] text-dim">— 到底啦 —</span>}
          </div>
        )}
      </div>

      <form className="shrink-0 flex items-center gap-2 px-3 py-2.5 bg-s2/70" onSubmit={(e) => { e.preventDefault(); send(); }}>
        <Avatar size={30} name={user?.nickname || "我"} hue={322} />
        <input ref={inputRef} value={text} onChange={(e) => setText(e.target.value)}
          onFocus={() => { if (!user) setLoginOpen(true); }}
          placeholder={user ? "说点什么…" : "登录后参与评论"}
          className="flex-1 min-w-0 h-9 rounded-(--r-ctl) bg-s4 px-3.5 text-[12.5px] text-on placeholder-dim outline-none focus:bg-s3" />
        <button type="submit" disabled={!text.trim() || sending}
          className={`w-9 h-9 rounded-full flex items-center justify-center pressable ${text.trim() ? "brand-grad glow-neon" : "bg-s3 text-dim"}`}>
          {sending ? <span className="w-4 h-4 spinner" /> : <ISendF size={16} />}
        </button>
      </form>
    </div>
  );
}
/* ================= 图文正文（吃瓜） ================= */
export function ArticlePanel({ title, html, cover, hot, onClose }: {
  title: string; html: string; cover?: string; hot?: number; onClose: () => void;
}) {
  return (
    <div className="flex flex-col h-full">
      <div className="shrink-0 flex items-center gap-2 px-4 h-12">
        <span className="text-[13.5px] font-bold text-on">图文详情</span>
        {hot ? <span className="text-[10.5px] text-mut">{fmt(hot)} 热度</span> : null}
        <button onClick={onClose} aria-label="关闭" className="ml-auto w-7 h-7 rounded-full bg-s3 flex items-center justify-center text-mut pressable">
          <IClose size={13} />
        </button>
      </div>
      <div className="flex-1 scroll-y px-4 pb-6">
        {cover && <img src={cover} alt="" className="w-full rounded-(--r-md) mb-3 object-cover" />}
        <h2 className="text-[16px] font-bold text-on leading-snug">{title}</h2>
        <div className="article-body mt-3" dangerouslySetInnerHTML={{ __html: html }} />
        {!html && <p className="text-[12px] text-dim mt-4">这篇内容没有正文，可能只有图片或视频。</p>}
      </div>
    </div>
  );
}