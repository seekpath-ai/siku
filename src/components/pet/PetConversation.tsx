import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import ReactMarkdown from 'react-markdown';
import { emit } from '@/lib/events';
import { CollapsibleText } from '@/components/ui/CollapsibleText';
import { useSkillMention } from '@/components/chat/useSkillMention';
import { useNavigate } from '@tanstack/react-router';
import { Send, Loader2, NotebookPen, Quote, ChevronDown, ChevronRight, Scissors, X, Paperclip, FileText, FilePlus2, CheckCircle2, AlertCircle, Square, Eraser } from 'lucide-react';
import { usePetStore } from '@/stores/petStore';
import type { PetContext } from '@/stores/petContextStore';
import { useEvidenceStore } from '@/stores/evidenceStore';
import { agentCancel, agentIsRunning, getChatMessages, getAgentSteps, noteCreateFromReply, settingsAppGet, settingsGet, settingsSet } from '@/lib/tauri';
import { parseEvidence } from '@/lib/evidence';
import { formatFileToolApproval } from '@/lib/agent-tools';
import type { EvidenceEntry } from '@/lib/evidence';
import { MarkdownLink } from '@/components/chat/FilePathLink';
import { splitArtifactSection } from '@/lib/artifactSection';
import { ArtifactSection } from '@/components/chat/ArtifactSection';
import { assistantMarkdownComponents, assistantRehypePlugins, assistantRemarkPlugins, markdownUrlTransform } from '@/components/chat/markdownConfig';
import { ApprovalCard } from '@/components/chat/ApprovalCard';
import { PetAskUserDialog } from '@/components/chat/AskUserDialog';
import { ApprovalPolicySwitch } from '@/components/chat/ApprovalPolicySwitch';
import { parseAttachments, isInlineImage, ATTACH_FILTERS, dispatchAttachmentPaths } from '@/lib/attachments';
import { ReasoningProcessCard } from '@/components/chat/ReasoningProcessCard';
import { AttachmentImage } from '@/components/ui/AttachmentImage';
import { StagedImageChip } from '@/components/ui/StagedImageChip';
import { SessionModelBadge } from '@/components/chat/SessionModelBadge';
import { useDialog } from '@/hooks/useDialog';
import { useImageAttachments } from '@/hooks/useImageAttachments';
import { useTextAttachments } from '@/hooks/useTextAttachments';
import { useFileDrop } from '@/hooks/useFileDrop';
import { useAgentEventStream } from '@/hooks/useAgentEventStream';
import { streamingToPhases, stepsToPhases } from '@/lib/agentPhases';
import type { AgentStreamEvent, AgentStep, ApprovalConfig, ChatAttachment, ChatMessage, ToolCallInfo } from '@/lib/types';

// ── Evidence citations ([^n] → clickable badge that highlights the PDF) ──
// Parsing/conversion helpers live in @/lib/evidence (shared with notes).

/** Structural subset of mdast nodes (mdast is not a direct dependency). */
interface MdastNode {
  type: string;
  value?: string;
  url?: string;
  children?: MdastNode[];
}

/** remark plugin: turn [^n] text markers into `cite:n` links so the renderer
 *  can swap them for clickable evidence badges. Code spans/blocks hold their
 *  text in `value` (not text children), so they are naturally excluded. */
function remarkCitations() {
  return (tree: MdastNode) => {
    const walk = (node: MdastNode) => {
      if (!Array.isArray(node.children)) return;
      const out: MdastNode[] = [];
      for (const child of node.children) {
        if (child.type === 'text' && child.value && /\[\^\d+\]/.test(child.value)) {
          for (const part of child.value.split(/(\[\^\d+\])/)) {
            const m = /^\[\^(\d+)\]$/.exec(part);
            if (m) {
              out.push({ type: 'link', url: `cite:${m[1]}`, children: [{ type: 'text', value: m[1] }] });
            } else if (part) {
              out.push({ type: 'text', value: part });
            }
          }
        } else {
          walk(child);
          out.push(child);
        }
      }
      node.children = out;
    };
    walk(tree);
  };
}

/** Shared markdown renderer for pet messages: markdown + math + evidence
 *  citation badges. (Exported for tests.) */
export function PetMarkdown({ content, onCitation }: { content: string; onCitation?: (ev: EvidenceEntry) => void }) {
  // The backend appends the same `📎 本轮产物` Markdown footer used by the
  // main chat. Split it before markdown rendering so the pet panel gets the
  // same compact artifact grid instead of one block-level list row per file.
  const split = useMemo(() => splitArtifactSection(content), [content]);
  const { clean, evidence } = useMemo(() => parseEvidence(split.body), [split.body]);
  return (
    <>
      <ReactMarkdown
        remarkPlugins={[...assistantRemarkPlugins, remarkCitations]}
        rehypePlugins={assistantRehypePlugins}
        // Keep our internal cite: scheme (the default transform blanks
        // non-whitelisted protocols); everything else defers to the shared
        // transform (siku-path chips, local absolute paths for images).
        urlTransform={(url) => (url.startsWith('cite:') ? url : markdownUrlTransform(url))}
        components={{
          ...assistantMarkdownComponents,
          a: ({ href, children }: { href?: string; children?: React.ReactNode }) => {
            const cite = /^cite:(\d+)$/.exec(href ?? '');
            if (cite) {
              const n = Number(cite[1]);
              const ev = evidence.get(n);
              const clickable = !!ev && !!onCitation;
              return (
                <button
                  type="button"
                  // Tooltip shows the quoted evidence itself, so a mismatched
                  // citation is diagnosable at a glance (quote content vs
                  // highlight position).
                  title={ev
                    ? `${ev.page != null ? `第 ${ev.page} 页 · ` : ''}${ev.exact.length > 120 ? `${ev.exact.slice(0, 120)}…` : ev.exact}`
                    : '未找到该引用的证据'}
                  disabled={!clickable}
                  onClick={() => ev && onCitation?.(ev)}
                  className={`inline-block align-super mx-0.5 px-1 rounded text-[10px] leading-4 ${
                    clickable
                      ? 'bg-primary/15 text-primary hover:bg-primary/30 cursor-pointer'
                      : 'bg-surface-hover text-text-secondary/60 cursor-default'
                  }`}
                >
                  {n}
                </button>
              );
            }
            // MarkdownLink handles siku-path: chips; the shared transform has
            // already blanked javascript:/data: etc., so web links are safe.
            return <MarkdownLink href={href}>{children}</MarkdownLink>;
          },
        }}
      >
        {clean}
      </ReactMarkdown>
      <ArtifactSection artifacts={split.artifacts} />
    </>
  );
}

// ── Message rendering (lightweight, matches chat styles) ──

/** Collapsible card listing all evidence citations of a reply: the parsed
 *  entries (page + quote) as clickable rows that highlight the PDF passage —
 *  the audit view the per-badge tooltips can't give (all evidence at a
 *  glance). Raw JSON stays hidden; this renders the parsed form. */
function EvidenceListCard({ evidence, onCitation }: {
  evidence: Map<number, EvidenceEntry>;
  onCitation?: (ev: EvidenceEntry) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const entries = [...evidence.entries()].sort((a, b) => a[0] - b[0]);
  return (
    <div className="not-prose mt-1.5 rounded-lg border border-codex-border/70 bg-codex-surface/30 overflow-hidden">
      <button
        type="button"
        onClick={() => setExpanded(!expanded)}
        className="flex items-center gap-1.5 w-full px-2.5 py-1.5 text-left hover:bg-codex-hover/40 transition-colors"
      >
        <Quote size={12} className="text-codex-accent" />
        <span className="text-[11px] font-medium text-codex-secondary">
          证据引用 · {entries.length} 条
        </span>
        <span className="ml-auto">
          {expanded ? (
            <ChevronDown size={12} className="text-codex-muted" />
          ) : (
            <ChevronRight size={12} className="text-codex-muted" />
          )}
        </span>
      </button>
      {expanded && (
        <div className="px-2.5 py-1.5 border-t border-codex-border/50 space-y-1">
          {entries.map(([n, ev]) => (
            <button
              key={n}
              type="button"
              disabled={!onCitation}
              onClick={() => onCitation?.(ev)}
              title="在 PDF 中定位并高亮该证据"
              className="flex items-start gap-1.5 w-full text-left rounded px-1 py-0.5 hover:bg-codex-hover/40 transition-colors disabled:cursor-default"
            >
              <span className="shrink-0 inline-block px-1 rounded text-[10px] leading-4 bg-primary/15 text-primary">
                {n}
              </span>
              {ev.page != null && (
                <span className="shrink-0 text-[10px] leading-4 text-text-secondary/60">
                  第 {ev.page} 页
                </span>
              )}
              <span className="text-[11px] leading-4 text-text-secondary/80 line-clamp-2">
                「{ev.exact}」
              </span>
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

function PetMessage({ msg, onCitation, onSaveNote, saving }: {
  msg: ChatMessage;
  onCitation?: (ev: EvidenceEntry) => void;
  onSaveNote?: (msg: ChatMessage) => void;
  saving?: boolean;
}) {
  // Parsed once here for the audit card; PetMarkdown parses internally for
  // the citation badges (cheap: one regex + one JSON.parse per render).
  const evidence = useMemo(() => parseEvidence(msg.content).evidence, [msg.content]);
  if (msg.role === 'user') {
    const images = parseAttachments(msg.attachments).filter(isInlineImage);
    const imageSlides = images.map((att, idx) => ({
      src: `data:${att.mime};base64,${att.base64 ?? ''}`,
      alt: att.name || `图片 ${idx + 1}`,
    }));
    return (
      <div className="flex justify-end">
        <div className="max-w-[82%] bg-surface px-3 py-2 rounded-xl rounded-tr-sm text-[13px] text-text-primary">
          <CollapsibleText
            maxHeight={200}
            gradientFrom="from-surface"
            buttonClassName="mt-1 inline-flex items-center gap-0.5 text-[11px] text-text-secondary/60 hover:text-primary transition-colors"
          >
            <span className="whitespace-pre-wrap">{msg.display_content ?? msg.content}</span>
          </CollapsibleText>
          {images.length > 0 && (
            <div className="flex flex-wrap gap-1.5 mt-1.5">
              {images.map((att, idx) => (
                <AttachmentImage
                  key={idx}
                  att={att}
                  alt={att.name || `图片 ${idx + 1}`}
                  slides={imageSlides}
                  index={idx}
                  className="max-w-[96px] max-h-[96px] object-cover rounded-lg border border-surface-hover"
                />
              ))}
            </div>
          )}
        </div>
      </div>
    );
  }
  return (
    <div className="flex justify-start">
      {/* w-full within the 95% cap so replies align with the reasoning card. */}
      <div className="w-full max-w-[95%] prose prose-sm prose-invert max-w-none [&>*:first-child]:mt-0">
        <PetMarkdown content={msg.content} onCitation={onCitation} />
        {evidence.size > 0 && (
          <EvidenceListCard evidence={evidence} onCitation={onCitation} />
        )}
        {/* Deterministic save: converts evidence citations to footnotes with
            deep links instead of relying on the model to call note_write. */}
        {onSaveNote && msg.content.trim() && (
          <button
            type="button"
            disabled={saving}
            onClick={() => onSaveNote(msg)}
            className="mt-1 inline-flex items-center gap-1 text-[11px] text-text-secondary/50 hover:text-primary transition-colors disabled:opacity-40"
          >
            {saving ? <Loader2 size={11} className="animate-spin" /> : <NotebookPen size={11} />}
            存为笔记
          </button>
        )}
      </div>
    </div>
  );
}

// ── Domain agent names + quick commands per page ──

// Keyed by session.domain (built-in agent id).
export const DOMAIN_ID_NAMES: Record<string, string> = {
  note_organizer: '笔记整理',
  literature_analyzer: '文献分析',
  research_tracker: '科研追踪',
  knowledge_curator: '知识库整理',
  chat_summarizer: '对话总结',
  skill_reviewer: '安全审查',
};

// Keyed by page type (context.page) — fallback when no session yet.
export const DOMAIN_NAMES: Record<string, string> = {
  notes: '笔记整理',
  library: '文献分析',
  reader: '文献分析',
  research: '科研追踪',
  knowledge: '知识库整理',
  chat: '对话总结',
};


const QUICK_COMMANDS: Record<string, string[]> = {
  notes: ['整理这篇笔记', '提炼要点', '补充标签', '检查错别字'],
  library: ['总结这篇文献', '提炼要点', '翻译摘要', '保存总结到笔记'],
  reader: ['解释当前段落', '总结这篇文献', '提炼核心观点'],
  research: ['总结课题进展', '发现相关文献', '梳理研究现状'],
  knowledge: ['整理当前条目', '提炼要点', '补充标签'],
  chat: ['总结对话', '提炼行动项'],
};

/** Quick command that depends on the LIVE text selection in the main
 *  window's reader — meaningless in a detached window. */
const SELECTION_COMMAND = '解释当前段落';

interface PetConversationProps {
  /** Context chip + quick commands. Null shows the generic empty state. */
  context: PetContext | null;
  /** False in a detached window: hide actions that need the live selection. */
  liveSelection?: boolean;
}

/** The pet conversation content: message list, streaming, approval, quick
 *  commands and the input box. Used both by the floating panel in the main
 *  window (Pet) and by the standalone PetChatWindow. Session state lives in
 *  the backend and `agent:event` is broadcast to every webview, so multiple
 *  windows can attach to the same session and stay in sync. */
export function PetConversation({ context, liveSelection = true }: PetConversationProps) {
  const store = usePetStore();
  const [input, setInput] = useState('');
  const navigate = useNavigate();
  const inputRef = useRef<HTMLTextAreaElement>(null);

  // Inline toast for transient feedback (save success/failure, hints). The
  // global <Dialog /> lives only in the main window's AppShell, so modal
  // alerts from here are hidden behind a maximized panel and NEVER render in
  // the detached pet window — an inline toast works in both.
  const [toast, setToast] = useState<{ kind: 'success' | 'error'; text: string } | null>(null);
  const toastTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const showToast = useCallback((kind: 'success' | 'error', text: string) => {
    setToast({ kind, text });
    if (toastTimer.current) clearTimeout(toastTimer.current);
    toastTimer.current = setTimeout(() => setToast(null), 3200);
  }, []);
  useEffect(() => () => {
    if (toastTimer.current) clearTimeout(toastTimer.current);
  }, []);

  const { confirm } = useDialog();

  // 技能 @ 提及：键入 @（或 /）弹出技能面板，选中按需挂载到本会话并插入
  // 提示文本。挂载失败走内联 toast——全局 Dialog 在独立宠物窗口不渲染。
  const skillMention = useSkillMention({
    input,
    setInput,
    textareaRef: inputRef,
    sessionId: store.session?.id ?? null,
    selectedSkills: store.session?.selected_skills ?? [],
    onSkillsChange: (next) => {
      const s = usePetStore.getState().session;
      if (s) store.setSession({ ...s, selected_skills: next });
    },
    disabled: store.streaming,
    onError: (msg) => showToast('error', msg),
  });

  // Clear the session from the input bar (surfaced from the retired ⋯ menu).
  const handleClearSession = async () => {
    if (!store.session || store.streaming) return;
    const ok = await confirm(
      '清空当前会话的全部对话记录？此操作不可恢复，下次打开将开始新会话。',
      { title: '清空会话记录', danger: true }
    );
    if (!ok) return;
    const sessionId = store.session.id;
    try {
      await store.clearSession();
      // Other windows (main panel / detached chat) each hold their own store
      // instance — tell them this session is gone so they don't keep showing
      // a deleted conversation.
      emit('pet:session-cleared', sessionId).catch(() => {});
      showToast('success', '已清空会话记录');
    } catch (err) {
      console.error('clear pet session:', err);
      showToast('error', `清空失败：${err instanceof Error ? err.message : String(err)}`);
    }
  };

  // Approval policy quick switch: bound to the pet-level `pet.approval`
  // setting (governs all domain/pet sessions), NOT the global
  // default_approval — that one doubles as the new-agent template default
  // and stays untouched. Unset → display (and fall back to) the global
  // default.
  const [approval, setApproval] = useState<ApprovalConfig>({ mode: 'auto' });
  useEffect(() => {
    (async () => {
      try {
        const raw = await settingsGet('pet.approval');
        if (raw) {
          setApproval(JSON.parse(raw) as ApprovalConfig);
          return;
        }
      } catch { /* fall through to the global default */ }
      try {
        const s = await settingsAppGet();
        setApproval(s.default_approval);
      } catch { /* keep the local default */ }
    })();
  }, []);
  const pickApprovalMode = (mode: ApprovalConfig['mode']) => {
    if (mode === approval.mode) return;
    const next = { ...approval, mode };
    setApproval(next);
    settingsSet('pet.approval', JSON.stringify(next)).catch((err) =>
      console.error('save pet approval:', err)
    );
  };

  // Image attachments (upload + paste + OS screenshot, max 3). No global
  // Ctrl+Shift+S here — that shortcut belongs to the main chat input.
  const {
    images,
    addImageData,
    removeImage,
    clearImages,
    shotArmed,
    startScreenshot,
    handlePaste,
  } = useImageAttachments({
    max: 3,
    draftKey: store.session?.id ? `siku.pet.images.${store.session.id}` : null,
    onAttached: () => inputRef.current?.focus(),
    onError: (msg) => showToast('error', msg),
  });

  // Text attachments (documents extracted to text) — same machinery as the
  // main chat, so the pet window accepts the same files.
  const {
    attachments: textAttachments,
    addPath: addTextPath,
    removeAttachment,
    clearAttachments,
    toMessageBlock,
  } = useTextAttachments();

  // Attach entry: picker and window drag & drop both funnel into the shared
  // dispatcher (images inline as base64, documents extracted to text).
  const attachPaths = async (paths: string[]) => {
    const failures = await dispatchAttachmentPaths(paths, {
      imageExists: (name) => images.some((a) => a.name === name),
      addImage: addImageData,
      addTextPath: (path) => addTextPath(path),
    });
    if (failures.length > 0) {
      showToast('error', failures.join('；'));
    }
  };

  const handleAttach = async () => {
    try {
      const { open } = await import('@tauri-apps/plugin-dialog');
      const selected = await open({ multiple: true, directory: false, filters: ATTACH_FILTERS });
      const paths = Array.isArray(selected) ? selected : selected ? [selected] : [];
      await attachPaths(paths.filter((p): p is string => typeof p === 'string'));
    } catch (err) {
      console.error('Attach failed:', err);
    }
  };

  // OS file drag & drop (Tauri native): same pipeline as the picker.
  const { isDragging } = useFileDrop(attachPaths);

  // Citation badge click: highlight the quoted evidence in the reader. The
  // paper id comes from the session context (reader/library pages); in a
  // detached window the request is forwarded to the main window.
  const handleCitation = useCallback((ev: EvidenceEntry) => {
    const onPaperPage = context?.page === 'reader' || context?.page === 'library';
    const paperId = onPaperPage ? context?.objectId : null;
    if (!paperId) return;
    const payload = { paperId, page: ev.page, exact: ev.exact };
    if (liveSelection) {
      useEvidenceStore.getState().requestHighlight(payload);
      navigate({ to: '/reader/$paperId', params: { paperId } });
    } else {
      emit('pet:evidence-highlight', payload).catch(() => {});
    }
  }, [context, liveSelection, navigate]);

  // Save an assistant reply as a note. Deterministic: strips the evidence
  // block and appends GFM footnotes whose text is the quoted passage plus a
  // siku-reader:// deep link (see @/lib/evidence). Under a paper context the
  // note lands in the paper's collection folder tree (Zotero-style).
  const [savingNoteId, setSavingNoteId] = useState<string | null>(null);
  const handleSaveNote = useCallback(async (msg: ChatMessage) => {
    const onPaperPage = context?.page === 'reader' || context?.page === 'library';
    const paperId = onPaperPage ? context?.objectId : undefined;
    setSavingNoteId(msg.id);
    try {
      // The reply still holds `[^n]` markers + the ```evidence block; the backend
      // converts them into the note citation form (inline `[n]` links +
      // `## 参考文献`), identical to a 综述 note.
      const heading = /^#{1,6}\s+(.+?)\s*#*$/m.exec(parseEvidence(msg.content).clean)?.[1]?.trim();
      const title = (heading || (context?.title ? `${context.title} · 总结` : '智能体回复')).slice(0, 80);
      const note = await noteCreateFromReply(paperId ?? null, title, msg.content);
      showToast('success', `已保存到笔记「${note.title}」`);
    } catch (err) {
      showToast('error', `保存失败：${err instanceof Error ? err.message : String(err)}`);
    } finally {
      setSavingNoteId(null);
    }
  }, [context, showToast]);

  // Message list auto-scroll (same behavior as the main chat panel).
  const messagesRef = useRef<HTMLDivElement>(null);
  const bottomRef = useRef<HTMLDivElement>(null);
  const isNearBottomRef = useRef(true);
  const justOpenedRef = useRef(true);

  // Stream agent events for the pet session via the shared listener hook.
  // flushIntervalMs: 0 keeps the panel's per-event rendering (the backend
  // already merges deltas into ~40ms windows); the pet-specific semantics
  // (pending approval, post-done reload, bubble notify) stay in the
  // handlers below.
  const petSessionId = usePetStore((s) => s.session?.id ?? null);
  const onPetDelta = useCallback((stepIndex: number, content: string) => {
    const st = usePetStore.getState();
    st.setStreaming(true);
    st.appendDelta(stepIndex, content);
  }, []);
  const onPetReasoning = useCallback((stepIndex: number, content: string) => {
    const st = usePetStore.getState();
    st.setStreaming(true);
    st.ensureStreamingStep(stepIndex);
    st.appendStreamingReasoning(stepIndex, content);
  }, []);
  const onPetEvent = useCallback((e: AgentStreamEvent) => {
    const st = usePetStore.getState();
    switch (e.type) {
      case 'thinking':
        st.setStreaming(true);
        break;
      case 'tool_call':
        st.setStreaming(true);
        if (e.tool_call_id && e.tool_name && e.step_index !== undefined) {
          st.ensureStreamingStep(e.step_index);
          // 该轮产生工具调用：其已流出的文本迁出回复气泡，归入推理卡。
          st.migrateStreamToNarration(e.step_index);
          st.addStreamingToolCall(e.step_index, {
            id: e.tool_call_id,
            name: e.tool_name,
            arguments: e.tool_args || {},
            status: 'running',
          });
        }
        break;
      case 'tool_result':
        if (e.tool_call_id && e.step_index !== undefined) {
          st.ensureStreamingStep(e.step_index);
          st.updateStreamingToolCall(e.step_index, e.tool_call_id, {
            result: e.tool_result,
            status: (e.status as ToolCallInfo['status']) || 'completed',
            duration_ms: e.duration_ms,
          });
        }
        break;
      case 'step_complete':
        if (e.step_index !== undefined) {
          const cur = st.currentStreamingStep;
          if (cur && cur.step_index === e.step_index) st.finalizeStreamingStep(e.step_index);
        }
        break;
      case 'tool_approval_required': {
        const stepIndex = e.step_index;
        // `outside_write_base` is computed by the backend and rides the
        // approval event; carry it into the pending approval (and the tool
        // card below) so the card can flag an out-of-directory write.
        const outsideWriteBase = e.outside_write_base === true;
        st.setPendingApproval({
          toolCallId: e.tool_call_id ?? '',
          toolName: e.tool_name ?? '',
          args: e.tool_args ? JSON.stringify(e.tool_args, null, 1) : '',
          stepIndex,
          outsideWriteBase,
        });
        if (e.tool_call_id && e.tool_name && stepIndex !== undefined) {
          st.ensureStreamingStep(stepIndex);
          st.migrateStreamToNarration(stepIndex);
          st.updateStreamingToolCall(stepIndex, e.tool_call_id, {
            status: 'pending',
            outside_write_base: outsideWriteBase,
          });
          st.addStreamingToolCall(stepIndex, {
            id: e.tool_call_id,
            name: e.tool_name,
            arguments: e.tool_args || {},
            status: 'pending',
            outside_write_base: outsideWriteBase,
          });
        }
        break;
      }
      case 'ask_user': {
        // The agent is blocked waiting for an answer; without rendering this
        // the question was invisible here and the turn sat until the backend
        // timeout expired.
        try {
          const raw = e.content ? JSON.parse(e.content) : null;
          const parsed = Array.isArray(raw) ? raw : raw?.questions;
          if (Array.isArray(parsed) && parsed.length > 0) {
            st.setPendingQuestions(parsed);
          }
        } catch {
          /* ignore malformed questions */
        }
        break;
      }
      case 'done':
      case 'cancelled':
      case 'error': {
        st.setStreaming(false);
        st.setPendingApproval(null);
        st.setPendingQuestions(null);
        // Mid-turn failures (e.g. context-size 400) are persisted server-side
        // with their partial text and steps — same as a cancel — so fall
        // into the same history reload below to render the 推理过程 card and
        // the ❌ message, then surface the error banner.
        if (e.type === 'error') {
          st.setError(e.content || '调用失败');
        }
        const cur = st.currentStreamingStep;
        if (cur) st.finalizeStreamingStep(cur.step_index);
        if (st.session) {
          const sid = st.session.id;
          const reload = () => Promise.all([
            getChatMessages(sid),
            // 步骤失败降级为无推理卡，消息对齐仍要照常完成。
            getAgentSteps(sid).catch((err) => {
              console.error('pet reload steps:', err);
              return [] as AgentStep[];
            }),
          ]);
          const applyReloaded = ([page, steps]: [{ messages: ChatMessage[] }, AgentStep[]]) => {
            const msgs = page.messages;
            // Attribute steps the backend left unlinked to the latest
            // assistant reply so their card still renders in history.
            const lastAssistant = [...msgs].reverse().find((m) => m.role === 'assistant');
            const linked = lastAssistant
              ? steps.map((s) => (s.message_id === null ? { ...s, message_id: lastAssistant.id } : s))
              : steps;
            usePetStore.setState({ messages: msgs, agentSteps: linked, streamContent: '' });
            // History cards now come from persisted steps; drop the
            // live copy so it is not rendered twice.
            usePetStore.getState().clearStreamingSteps();
            // Signal completion so the panel lands on the final reply
            // (handled by the completionNonce effect below). The
            // completion swap collapses the live reasoning card, and
            // the smooth auto-scroll may have disengaged mid-run (its
            // own scroll events flip isNearBottomRef), so without this
            // the view can stay stranded with the reply off-screen.
            usePetStore.setState((s) => ({ completionNonce: s.completionNonce + 1 }));
          };
          (async () => {
            try {
              applyReloaded(await reload());
            } catch (err) {
              // Retry once after a short delay — transient failures
              // (e.g. the DB briefly locked by a concurrent sync write)
              // usually clear immediately.
              console.error('pet reload messages:', err);
              try {
                await new Promise((r) => setTimeout(r, 800));
                applyReloaded(await reload());
              } catch (err2) {
                // Never lose the reply: fall back to the streamed content
                // as a local-only message. A later successful reload
                // replaces the whole list, so this cannot duplicate.
                console.error('pet reload retry failed:', err2);
                const streamed = usePetStore.getState().streamContent;
                if (streamed.trim()) {
                  const localMsg: ChatMessage = {
                    id: `local-${Date.now()}`,
                    session_id: sid,
                    role: 'assistant',
                    content: streamed,
                    reasoning_content: null,
                    tool_calls: null,
                    citations: null,
                    model: null,
                    tokens_used: null,
                    tokens_in: null,
                    tokens_in_hit: null,
                    tokens_out: null,
                    attachments: null,
                    user_tag: null,
                    created_at: new Date().toISOString(),
                  };
                  usePetStore.setState((s) => ({ messages: [...s.messages, localMsg], streamContent: '' }));
                  // Keep the live streaming steps — without persisted
                  // steps they are the only copy of the reasoning chain.
                  usePetStore.setState((s) => ({ completionNonce: s.completionNonce + 1 }));
                } else {
                  usePetStore.setState({ streamContent: '' });
                }
              }
            }
          })();
        }
        break;
      }
      default:
        break;
    }
    // 完成态由球旁状态卡展示（含任务名），不再额外弹气泡。
  }, []);
  useAgentEventStream({
    sessionId: petSessionId,
    flushIntervalMs: 0,
    onDelta: onPetDelta,
    onReasoning: onPetReasoning,
    onEvent: onPetEvent,
  });

  // Heal a stale streaming flag when (re)attaching to a session. Minimizing
  // the panel unmounts this component (Pet.tsx renders null when closed), so
  // a turn that finishes while the panel is hidden leaves `streaming` stuck
  // at true with the cancel token long gone — the stop button shows but does
  // nothing (and the page-context rebind stays blocked by the same flag).
  // The reverse also happens: reattaching to a session whose turn is still
  // running must re-arm the stop button immediately instead of waiting for
  // the next stream event. Mirrors the ChatPanel reconciliation.
  useEffect(() => {
    if (!petSessionId) return;
    agentIsRunning(petSessionId)
      .then((running) => {
        const st = usePetStore.getState();
        if (st.session?.id !== petSessionId) return; // switched again meanwhile
        if (st.streaming !== running) st.setStreaming(running);
      })
      .catch(() => {});
  }, [petSessionId]);

  const scrollToBottom = useCallback((behavior: ScrollBehavior) => {
    bottomRef.current?.scrollIntoView({ behavior });
  }, []);

  const updateNearBottom = useCallback(() => {
    const container = messagesRef.current;
    if (!container) return;
    const distance = container.scrollHeight - container.scrollTop - container.clientHeight;
    isNearBottomRef.current = distance < 80;
  }, []);

  // Reset the "just opened" flag whenever the panel becomes visible so we
  // scroll to the bottom on first render after opening.
  useEffect(() => {
    if (store.open) {
      justOpenedRef.current = true;
    }
  }, [store.open]);

  // Keep the pet message list scrolled to the latest output.
  // - On first open, jump to the bottom immediately.
  // - While streaming, only auto-scroll if the user is already near the bottom.
  // - User-sent messages do NOT yank the view down, so scrolling back to read
  //   history is preserved.
  useEffect(() => {
    if (justOpenedRef.current && store.messages.length > 0) {
      justOpenedRef.current = false;
      requestAnimationFrame(() => scrollToBottom('auto'));
      return;
    }
    justOpenedRef.current = false;

    if (store.streaming && isNearBottomRef.current) {
      requestAnimationFrame(() => scrollToBottom('smooth'));
    }
  }, [store.messages, store.streamContent, store.streamingSteps, store.currentStreamingStep, store.streaming, scrollToBottom]);

  // Land on the final reply once a run's persisted messages have loaded.
  // Fires after the completion swap (live card → collapsed history card) has
  // been committed, so the destination is the final layout, not a moving
  // streaming target.
  const completionNonce = usePetStore((s) => s.completionNonce);
  useEffect(() => {
    if (completionNonce === 0) return;
    requestAnimationFrame(() => scrollToBottom('auto'));
  }, [completionNonce, scrollToBottom]);

  // Persisted tool-call/reasoning steps grouped by message (history cards).
  const stepsByMessage = useMemo(() => {
    const map = new Map<string, AgentStep[]>();
    for (const s of store.agentSteps) {
      if (!s.message_id) continue;
      const list = map.get(s.message_id) || [];
      list.push(s);
      map.set(s.message_id, list);
    }
    return map;
  }, [store.agentSteps]);

  // The pending approval carries its arguments as a JSON string. Parse it once
  // and derive both the editable args and the display text from that single
  // parse (two independent `JSON.parse` calls could disagree); when the string
  // is not a JSON object the raw string stays the display text and the editor
  // falls back to `{}`, as before.
  const pendingApproval = store.pendingApproval;
  const pendingApprovalArgs = useMemo(() => {
    if (!pendingApproval) return null;
    try {
      const parsed: unknown = JSON.parse(pendingApproval.args);
      return parsed && typeof parsed === 'object' && !Array.isArray(parsed)
        ? (parsed as Record<string, unknown>)
        : null;
    } catch {
      return null;
    }
  }, [pendingApproval]);
  // Backend-injected `_`-prefixed pseudo-arguments are re-injected on
  // execution, so they are hidden here (and from the "修改参数" editor).
  const displayApprovalArgs = useMemo(
    () =>
      pendingApprovalArgs
        ? Object.fromEntries(Object.entries(pendingApprovalArgs).filter(([key]) => !key.startsWith('_')))
        : {},
    [pendingApprovalArgs]
  );
  const approvalPreview = pendingApproval
    ? formatFileToolApproval(pendingApproval.toolName, displayApprovalArgs)
    : null;

  const handleStop = () => {
    if (petSessionId) agentCancel(petSessionId).catch(() => {});
  };

  const handleSend = async () => {
    const text = input.trim();
    if ((!text && images.length === 0 && textAttachments.length === 0) || store.streaming) return;
    const skillHint = skillMention.takeFocusHint();
    const imagePathBlock = images
      .filter((a) => a.path)
      .map((a) => `<image name="${xmlAttr(a.name)}" path="${xmlAttr(a.path!)}" />`)
      .join('\n');
    const attachments: ChatAttachment[] | undefined = images.length
      ? images.map((a) => ({ mime: a.mime, base64: a.base64, name: a.name, path: a.path }))
      : undefined;
    setInput('');
    clearAttachments();
    clearImages();
    if (inputRef.current) inputRef.current.style.height = 'auto';
    await store.send([skillHint, toMessageBlock(), imagePathBlock, text].filter(Boolean).join('\n\n'), attachments);
  };

  const handleQuick = (cmd: string) => {
    // "解释当前段落" always uses the CURRENT selection (live from the
    // context store), not the snapshot baked into the session at creation.
    if (cmd === SELECTION_COMMAND) {
      const sel = context?.selectedText?.trim();
      if (sel) {
        store.send(`解释当前段落：\n"${sel}"`);
      } else {
        showToast('error', '请先在 PDF 中划选要解释的段落，再点击「解释当前段落」。');
      }
      return;
    }
    store.send(cmd);
  };

  const quickCommands = (context ? QUICK_COMMANDS[context.page] ?? [] : [])
    .filter((cmd) => liveSelection || cmd !== SELECTION_COMMAND);

  return (
    <div className="relative flex-1 min-h-0 flex flex-col">
      {/* Inline toast — see showToast for why this replaces modal alerts. */}
      {toast && (
        <div
          className={`absolute top-2 left-1/2 -translate-x-1/2 z-50 max-w-[85%] flex items-start gap-1.5 px-3 py-1.5 rounded-lg shadow-lg text-[12px] leading-4 bg-surface border ${
            toast.kind === 'success'
              ? 'border-emerald-500/40 text-emerald-400'
              : 'border-red-500/40 text-red-400'
          }`}
        >
          {toast.kind === 'success' ? (
            <CheckCircle2 size={13} className="mt-px shrink-0" />
          ) : (
            <AlertCircle size={13} className="mt-px shrink-0" />
          )}
          <span className="break-words">{toast.text}</span>
        </div>
      )}
      {/* File drop overlay — the listener is window-wide (useFileDrop). */}
      {isDragging && (
        <div className="absolute inset-0 z-50 bg-background/70 backdrop-blur-[1px] pointer-events-none p-2">
          <div className="w-full h-full rounded-xl border-2 border-dashed border-primary/60 flex flex-col items-center justify-center gap-1.5">
            <FilePlus2 size={20} className="text-primary" />
            <div className="text-primary text-[12px] font-medium">松开以添加附件</div>
          </div>
        </div>
      )}
      {/* Messages */}
      <div ref={messagesRef} onScroll={updateNearBottom} className="flex-1 min-h-0 overflow-y-auto p-3 space-y-3">
        {context && (
          <div>
            <span className="inline-flex items-center gap-1 text-[11px] px-2 py-0.5 rounded-full bg-primary/10 text-primary max-w-full truncate">
              {context.title}
            </span>
          </div>
        )}
        {store.loading && (
          <div className="flex items-center gap-2 text-xs text-text-secondary/60">
            <Loader2 size={12} className="animate-spin" /> 正在准备…
          </div>
        )}
        {store.error && (
          <div className="text-xs text-red-400 bg-red-500/5 border border-red-500/20 rounded-lg px-3 py-2">
            {store.session ? `调用失败：${store.error}` : `无法启动该页面的智能体：${store.error}`}
            {!store.session && (
              <div className="text-text-secondary/60 mt-1">可在「设置 → 宠物」中启用对应智能体。</div>
            )}
          </div>
        )}
        {/* Messages ALWAYS render — the phases card used to gate this whole
            block, so an empty step list (e.g. right after sending a follow-up)
            unmounted every message, the scroll position clamped to the top,
            and the next auto-scroll visibly swept through the history. */}
        {store.messages.map((m) => {
          const mSteps = m.role === 'assistant' ? stepsByMessage.get(m.id) : undefined;
          return (
            <div key={m.id} className="space-y-1.5">
              {mSteps && mSteps.length > 0 && (
                <div className="flex justify-start">
                  <div className="w-full max-w-[95%]">
                    <ReasoningProcessCard phases={stepsToPhases(mSteps)} streaming={false} defaultCollapsed />
                  </div>
                </div>
              )}
              <PetMessage msg={m} onCitation={handleCitation} onSaveNote={handleSaveNote} saving={savingNoteId === m.id} />
            </div>
          );
        })}
        {/* Live (or not-yet-persisted) turn: card from streaming steps, below
            the existing messages and above the streaming reply. */}
        {(() => {
          const phases = streamingToPhases(store.streamingSteps, store.currentStreamingStep);
          if (phases.length === 0) return null;
          return (
            <div className="flex justify-start">
              <div className="w-full max-w-[95%]">
                <ReasoningProcessCard phases={phases} streaming={store.streaming} defaultCollapsed />
              </div>
            </div>
          );
        })()}
        {store.streamContent && (
          <div className="flex justify-start">
            <div className="w-full max-w-[95%] prose prose-sm prose-invert max-w-none [&>*:first-child]:mt-0">
              <PetMarkdown content={store.streamContent} onCitation={handleCitation} />
              <span className="inline-block w-1.5 h-3.5 bg-primary animate-pulse ml-0.5 align-middle rounded-sm" />
            </div>
          </div>
        )}
        {store.messages.length === 0 && !store.loading && !store.streaming && (
          <div className="text-center text-xs text-text-secondary/50 py-4">
            {context
              ? `我可以针对「${context.title}」帮你处理，试试下面的快捷指令`
              : '打开笔记、文献、课题等内容后，我可以帮你处理'}
          </div>
        )}
        <div ref={bottomRef} />
      </div>

      {/* Approval — same four-decision card as the main chat. */}
      <PetAskUserDialog />

      {pendingApproval && store.session && (
        <div className="px-3 border-t border-surface-hover shrink-0">
          <ApprovalCard
            toolCallId={pendingApproval.toolCallId}
            toolName={pendingApproval.toolName}
            command={approvalPreview ?? pendingApproval.args}
            compact
            args={displayApprovalArgs}
            disableCommandCollapse={approvalPreview !== null}
            outsideWriteBase={pendingApproval.outsideWriteBase === true}
            sessionId={store.session.id}
            onDecision={(decision, localResult) => {
              const a = store.pendingApproval;
              if (!a || a.stepIndex === undefined) return;
              if (decision === 'approve') {
                store.updateStreamingToolCall(a.stepIndex, a.toolCallId, { status: 'running' });
              } else {
                store.updateStreamingToolCall(a.stepIndex, a.toolCallId, {
                  status: 'error',
                  result: localResult ?? '用户拒绝了该操作',
                });
              }
            }}
            onSubmitFailed={(decision) => {
              const a = store.pendingApproval;
              if (decision === 'approve' && a?.stepIndex !== undefined) {
                store.updateStreamingToolCall(a.stepIndex, a.toolCallId, { status: 'pending' });
              }
            }}
            onSubmitted={() => store.setPendingApproval(null)}
          />
        </div>
      )}

      {/* Quick commands (fresh session only) */}
      {store.messages.length === 0 && context && quickCommands.length > 0 && !store.loading && !store.streaming && (
        <div className="px-3 pb-2 flex flex-wrap gap-1.5 shrink-0">
          {quickCommands.map((cmd) => (
            <button
              key={cmd}
              onClick={() => handleQuick(cmd)}
              disabled={store.streaming}
              className="px-2.5 py-1 rounded-full bg-surface-hover text-[11px] text-text-secondary hover:text-text-primary hover:bg-surface-hover/80 transition-colors disabled:opacity-40"
            >
              {cmd}
            </button>
          ))}
        </div>
      )}

      {/* Re-surface the most useful reader action when the user selects a
          new paragraph after the conversation has already started. Only in
          the main window, where the selection is live. */}
      {liveSelection &&
        store.messages.length > 0 &&
        context?.page === 'reader' &&
        context?.selectedText?.trim() &&
        !store.loading &&
        !store.streaming && (
          <div className="px-3 pb-2 flex flex-wrap gap-1.5 shrink-0">
            <button
              onClick={() => handleQuick(SELECTION_COMMAND)}
              disabled={store.streaming}
              className="px-2.5 py-1 rounded-full bg-primary/15 text-primary text-[11px] hover:bg-primary/25 transition-colors disabled:opacity-40"
            >
              解释当前段落
            </button>
          </div>
        )}

      {/* Input — same structure as the main chat MessageInput, trimmed to
          image upload + screenshot (paste comes with the shared hook). */}
      <div className="px-3 py-2.5 border-t border-surface-hover shrink-0 space-y-2">
        {shotArmed && (
          <div className="text-[11px] text-primary/80">
            正在等待截图：请在屏幕上框选区域，完成后自动附加（也可直接 Ctrl+V 粘贴图片；再点截图按钮取消）
          </div>
        )}
        <div className="relative rounded-lg border border-surface-hover bg-background transition-colors focus-within:border-primary/40">
          {skillMention.popover}
          {skillMention.chips}
          {(textAttachments.length > 0 || images.length > 0) && (
            <div className="flex flex-wrap gap-1.5 px-2 pt-2">
              {textAttachments.map((a) => (
                <span
                  key={a.id}
                  className="inline-flex items-center gap-1 px-2 py-1 rounded-md bg-primary/10 text-primary text-[11px] max-w-[160px]"
                  title={a.path}
                >
                  <FileText size={11} className="shrink-0" />
                  <span className="truncate">{a.name}</span>
                  <button
                    type="button"
                    onClick={() => removeAttachment(a.id)}
                    className="hover:text-red-400 shrink-0"
                    aria-label="移除附件"
                  >
                    <X size={11} />
                  </button>
                </span>
              ))}
              {images.map((a, idx) => (
                <StagedImageChip
                  key={a.id}
                  name={a.name}
                  previewUrl={a.previewUrl}
                  onRemove={() => removeImage(a.id)}
                  className="max-w-[160px]"
                  gallery={images.map((img) => ({ src: img.previewUrl, alt: img.name }))}
                  index={idx}
                />
              ))}
            </div>
          )}
          <textarea
            ref={inputRef}
            value={input}
            onChange={(e) => {
              setInput(e.target.value);
              skillMention.handleChange(e);
            }}
            onKeyDown={(e) => {
              if (skillMention.handleKeyDown(e)) return;
              if (e.key === 'Enter' && !e.shiftKey) {
                e.preventDefault();
                handleSend();
              }
            }}
            onInput={(e) => {
              const el = e.currentTarget;
              el.style.height = 'auto';
              el.style.height = `${Math.min(el.scrollHeight, 120)}px`;
            }}
            onPaste={handlePaste}
            placeholder="告诉我要做什么…"
            rows={1}
            className="w-full min-h-[36px] max-h-[120px] bg-transparent border-0 outline-0 focus:outline-none text-text-primary text-[13px] leading-relaxed px-3 py-2 resize-none placeholder:text-text-secondary/40"
          />
          <div className="flex items-center justify-between px-2 pb-1.5">
            <div className="flex items-center gap-1">
              {skillMention.button}
              <button
                type="button"
                onClick={handleAttach}
                disabled={store.streaming}
                className="w-7 h-7 rounded-md border-0 bg-transparent text-text-secondary/70 flex items-center justify-center hover:bg-surface-hover hover:text-text-primary transition-colors disabled:opacity-40"
                title="附加文件或图片"
              >
                <Paperclip size={15} />
              </button>
              <button
                type="button"
                onClick={startScreenshot}
                disabled={store.streaming}
                className={`w-7 h-7 rounded-md border-0 bg-transparent flex items-center justify-center hover:bg-surface-hover transition-colors disabled:opacity-40 ${
                  shotArmed
                    ? 'text-primary hover:text-primary'
                    : 'text-text-secondary/70 hover:text-text-primary'
                }`}
                title={shotArmed ? '等待截图…（截完自动附加；再点一次取消）' : '截图（调用系统截图工具，截完自动附加；也可直接粘贴图片）'}
              >
                <Scissors size={15} />
              </button>
              <ApprovalPolicySwitch
                mode={approval.mode}
                onPick={pickApprovalMode}
                compact
                titleSuffix="（对所有宠物智能体生效）"
              />
              {store.session && (
                <span className="text-[11px] flex items-center">
                  <SessionModelBadge
                    session={store.session}
                    onModelChange={(id) =>
                      store.setSessionModel(id).catch((err) => console.error('switch model:', err))
                    }
                    maxWidthClass="max-w-[110px]"
                    dropUp
                  />
                </span>
              )}
              {store.session && (
                <button
                  type="button"
                  onClick={handleClearSession}
                  disabled={store.streaming}
                  className="w-7 h-7 rounded-md border-0 bg-transparent text-text-secondary/70 flex items-center justify-center hover:bg-red-500/15 hover:text-red-400 transition-colors disabled:opacity-40"
                  title="清空本会话记录"
                >
                  <Eraser size={15} />
                </button>
              )}
            </div>
            {store.streaming ? (
              <button
                onClick={handleStop}
                className="w-8 h-8 rounded-lg bg-surface-hover text-text-primary flex items-center justify-center hover:bg-red-500/20 hover:text-red-400 transition-colors shrink-0"
                aria-label="中断"
                title="中断当前轮次（已生成的内容会保留）"
              >
                <Square size={13} />
              </button>
            ) : (
              <button
                onClick={handleSend}
                disabled={!input.trim() && images.length === 0}
                className="w-8 h-8 rounded-lg bg-primary/15 text-primary flex items-center justify-center hover:bg-primary/25 transition-colors disabled:opacity-40 disabled:cursor-not-allowed shrink-0"
                aria-label="发送"
              >
                <Send size={14} />
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}

function xmlAttr(value: string): string {
  return value.replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;');
}
