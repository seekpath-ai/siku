import ReactMarkdown from 'react-markdown';
import { User, Copy, Check, Paperclip, ChevronDown, ChevronUp, Tag, Download, Layers } from 'lucide-react';
import { memo, useEffect, useMemo, useState } from 'react';
import type { AgentStep, ChatMessage } from '@/lib/types';
import { parseToolCalls, stepsToPhases } from '@/lib/agentPhases';
import { parseAttachments, isInlineImage, isOutboundFile } from '@/lib/attachments';
import { FileAttachmentCard } from './FileAttachmentCard';
import { AgentAvatar } from './AgentAvatar';
import { useActiveAgentIdentity } from '@/hooks/useActiveAgentName';
import { chatMessageTag, saveTextFile, agentGetTurnContext } from '@/lib/tauri';
import { buildTurnMarkdown, turnExportFileName, type TurnContextSnapshot } from '@/lib/exportTurn';
import { ExportTurnDialog } from './ExportTurnDialog';
import { useChatStore } from '@/stores/chatStore';
import { AttachmentImage } from '@/components/ui/AttachmentImage';
import { ToolCallCard } from './ToolCallCard';
import { ReasoningProcessCard } from './ReasoningProcessCard';
import { ReasoningBlock } from './ReasoningBlock';
import { TurnContextDialog } from './TurnContextDialog';
import {
  assistantMarkdownComponents,
  assistantRehypePlugins,
  assistantRemarkPlugins,
  markdownUrlTransform,
} from './markdownConfig';
import { normalizeDisplayMathBlocks, normalizeMathDelimiters } from '@/lib/mathDelimiters';
import { ContextMenu } from '@/components/ui/ContextMenu';
import { CollapsibleText } from '@/components/ui/CollapsibleText';
import { splitArtifactSection } from '@/lib/artifactSection';
import { ArtifactSection } from './ArtifactSection';

interface Props {
  message: ChatMessage;
  agentSteps?: AgentStep[];
  /** Nearest user message before this one — exported together for context. */
  prevUserMessage?: ChatMessage;
  /** Search-jump flash: transient ring around the bubble. */
  highlighted?: boolean;
  /** 刚完成的回复：推理卡从展开态动画收起（流式态的平滑过渡）。 */
  collapseCardOnMount?: boolean;
}

function formatTime(iso: string): string {
  try {
    const d = new Date(iso);
    const time = d.toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' });
    const now = new Date();
    const sameDay =
      d.getFullYear() === now.getFullYear() &&
      d.getMonth() === now.getMonth() &&
      d.getDate() === now.getDate();
    if (sameDay) return time;
    const pad = (n: number) => String(n).padStart(2, '0');
    return `${d.getFullYear()}/${pad(d.getMonth() + 1)}/${pad(d.getDate())} ${time}`;
  } catch {
    return '';
  }
}

function formatTokenUsage(message: ChatMessage): string {
  if (message.tokens_in != null && message.tokens_out != null) {
    const hit = message.tokens_in_hit != null && message.tokens_in_hit > 0
      ? `（命中 ${message.tokens_in_hit}）`
      : '';
    return `输入 ${message.tokens_in}${hit} · 输出 ${message.tokens_out}`;
  }
  if (message.tokens_used != null && message.tokens_used > 0) {
    return `${message.tokens_used} tokens`;
  }
  return '';
}

interface ContentBlock {
  label: string;
  text: string;
}

/** Split a user message into its machine-generated blocks (context picker
 * output, attached text files) and the text the user actually typed. */
function extractBlocks(content: string): { blocks: ContentBlock[]; rest: string } {
  const blocks: ContentBlock[] = [];
  let rest = content;

  const ctx = rest.match(/<context>[\s\S]*?<\/context>/);
  if (ctx) {
    const names = [...ctx[0].matchAll(/# (?:笔记|文件)「([^」]*)」/g)].map((m) => m[1]);
    blocks.push({
      label: names.length > 0 ? `上下文：${names.join('、')}` : '上下文',
      text: ctx[0],
    });
    rest = rest.replace(ctx[0], '');
  }

  const fileRe = /<file name="([^"]*)"[^>]*>[\s\S]*?<\/file>/g;
  let m: RegExpExecArray | null;
  while ((m = fileRe.exec(content)) !== null) {
    blocks.push({ label: `附件「${m[1]}」`, text: m[0] });
  }
  rest = rest.replace(fileRe, '');

  return { blocks, rest: rest.trim() };
}

/** User message text: attachment/context blocks are collapsed into a
 * summary chip (click to expand); the typed text stays visible. */
function UserText({ content }: { content: string }) {
  const { blocks, rest } = useMemo(() => extractBlocks(content), [content]);
  const [expanded, setExpanded] = useState(false);

  if (blocks.length === 0) {
    return <p className="whitespace-pre-wrap [overflow-wrap:anywhere]">{content}</p>;
  }
  return (
    <>
      <button
        type="button"
        onClick={() => setExpanded((v) => !v)}
        className="inline-flex items-center gap-1.5 max-w-full px-2 py-1 mb-1.5 rounded-md bg-codex-hover/60 text-codex-muted text-[11px] hover:text-codex-primary transition-colors"
      >
        <Paperclip size={11} className="shrink-0" />
        <span className="truncate">{blocks.map((b) => b.label).join(' · ')}</span>
        {expanded ? <ChevronUp size={11} className="shrink-0" /> : <ChevronDown size={11} className="shrink-0" />}
      </button>
      {expanded && (
        <pre className="whitespace-pre-wrap font-mono text-[11px] leading-relaxed text-codex-muted bg-codex-bg/60 border border-codex-border/50 rounded-md p-2.5 mb-1.5 max-h-[320px] overflow-y-auto">
          {blocks.map((b) => b.text).join('\n\n')}
        </pre>
      )}
      {rest && <p className="whitespace-pre-wrap">{rest}</p>}
    </>
  );
}

// Memoized: during streaming the parent re-renders on every batched flush,
// and each history bubble re-parses ReactMarkdown/KaTeX on re-render. Props
// (message object, steps array from the memoized map) are referentially
// stable, so history bubbles skip those renders entirely.
function MessageBubbleInner({ message, agentSteps = [], prevUserMessage, highlighted = false, collapseCardOnMount = false }: Props) {
  const { name: agentName, color: agentColor } = useActiveAgentIdentity();
  const [copied, setCopied] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [exportDialogOpen, setExportDialogOpen] = useState(false);
  const isUser = message.role === 'user';
  const isSystem = message.role === 'system';
  const isTool = message.role === 'tool';
  const toolCalls = parseToolCalls(message.tool_calls);
  // Attachments have two shapes: inline images (user turns) and outbound file
  // metadata (assistant turns of remote IM sessions).
  const outboundFiles = useMemo(
    () => parseAttachments(message.attachments).filter(isOutboundFile),
    [message.attachments],
  );
  const userFiles = useMemo(
    () => (isUser ? parseAttachments(message.attachments).filter(isOutboundFile) : []),
    [isUser, message.attachments],
  );
  const inlineImages = useMemo(
    () => (isUser ? parseAttachments(message.attachments).filter(isInlineImage) : []),
    [isUser, message.attachments],
  );
  const inlineImageSlides = useMemo(
    () => inlineImages.map((att, idx) => ({
      src: `data:${att.mime};base64,${att.base64 ?? ''}`,
      alt: att.name || `图片 ${idx + 1}`,
    })),
    [inlineImages],
  );
  const hasLegacyReasoning = !!message.reasoning_content;
  const hasLegacyToolCalls = toolCalls.length > 0;
  const hasSteps = agentSteps.length > 0;
  // 本轮上下文 viewer: right-click the user avatar (see TurnContextDialog).
  const [ctxMenu, setCtxMenu] = useState<{ x: number; y: number } | null>(null);
  const [ctxOpen, setCtxOpen] = useState(false);
  // Bubble tagging (打标即搬运): experience → long-term memory, knowledge →
  // knowledge base, chitchat → mark only.
  const [tagMenuOpen, setTagMenuOpen] = useState(false);
  const [tagBusy, setTagBusy] = useState(false);

  const TAG_LABELS: Record<string, string> = {
    experience: '经验',
    knowledge: '私域知识',
    chitchat: '闲聊',
  };

  const handleTag = async (tag: 'experience' | 'knowledge' | 'chitchat' | null) => {
    setTagMenuOpen(false);
    if (tagBusy) return;
    setTagBusy(true);
    try {
      const updated = await chatMessageTag(message.id, tag);
      useChatStore.getState().patchMessage(updated);
    } catch (err) {
      console.error('tag message failed:', err);
    } finally {
      setTagBusy(false);
    }
  };

  useEffect(() => {
    if (!tagMenuOpen) return;
    const close = () => setTagMenuOpen(false);
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') close();
    };
    window.addEventListener('mousedown', close);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('mousedown', close);
      window.removeEventListener('keydown', onKey);
    };
  }, [tagMenuOpen]);

  // LLMs commonly emit \(...\) / \[...\] math; remark-math only reads $..$.
  // Normalize before render (code spans/blocks are left intact). The artifact
  // footer is split out first so it can be rendered as a compact grid instead
  // of one block-level Markdown list row per file. Hook stays above the early
  // return below.
  const displayContent = isUser
    ? message.display_content ?? message.content
    : message.content;
  const splitContent = useMemo(
    () =>
      isUser
        ? { body: displayContent, artifacts: [] }
        : splitArtifactSection(displayContent),
    [isUser, displayContent],
  );
  const normalizedContent = useMemo(
    () => (isUser ? splitContent.body : normalizeDisplayMathBlocks(normalizeMathDelimiters(splitContent.body))),
    [isUser, splitContent.body]
  );

  if (isSystem || isTool) return null;

  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(displayContent);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch { /* ignore */ }
  };

  // Export this turn (user message + reasoning chain + reply) as a markdown
  // file for troubleshooting/sharing. All data is already local. The options
  // dialog (snapshot checkbox) is skipped when there is no user message to
  // take a snapshot from.
  const handleExportClick = () => {
    if (exporting) return;
    if (prevUserMessage) setExportDialogOpen(true);
    else void doExport(false);
  };

  const doExport = async (includeContext: boolean) => {
    setExportDialogOpen(false);
    if (exporting) return;
    setExporting(true);
    try {
      let turnContext: TurnContextSnapshot | null = null;
      if (includeContext && prevUserMessage) {
        turnContext = await agentGetTurnContext(prevUserMessage.id).catch(() => null);
      }
      const md = buildTurnMarkdown({
        agentName,
        userMessage: prevUserMessage,
        assistantMessage: message,
        steps: agentSteps,
        turnContext,
      });
      const { save } = await import('@tauri-apps/plugin-dialog');
      const target = await save({
        defaultPath: turnExportFileName(agentName),
        filters: [{ name: 'Markdown', extensions: ['md'] }],
      });
      if (target) await saveTextFile(target, md);
    } catch (err) {
      console.error('export turn:', err);
    } finally {
      setExporting(false);
    }
  };

  const avatar = isUser ? (
    <div
      onContextMenu={(e) => {
        e.preventDefault();
        setCtxMenu({ x: e.clientX, y: e.clientY });
      }}
      title="右键查看本轮上下文"
      className="w-8 h-8 rounded-full shrink-0 flex items-center justify-center text-[14px] font-semibold bg-codex-surface border border-codex-border text-codex-primary cursor-context-menu"
    >
      <User size={16} />
    </div>
  ) : (
    <AgentAvatar name={agentName} color={agentColor} size={32} className="mt-0.5" />
  );

  const content = (
    <div className={`flex-1 min-w-0 pt-1 ${isUser ? 'text-right' : 'text-left'}`}>
      {isUser && (
        <div className="flex items-center justify-end gap-1 text-[11px] text-codex-muted mb-1">
          <span>{formatTime(message.created_at)}</span>
          <button
            onClick={handleCopy}
            className="opacity-0 group-hover/bubble:opacity-100 transition-opacity p-0.5 rounded hover:bg-codex-hover text-codex-muted hover:text-codex-primary"
            title="复制"
          >
            {copied ? <Check size={11} className="text-codex-accent" /> : <Copy size={11} />}
          </button>
        </div>
      )}

      {!isUser && (
        <div className="flex items-center gap-2 mb-1 flex-wrap">
          <span className="text-[13px] font-semibold text-codex-primary">{agentName}</span>
          {message.model && (
            <span className="text-[10px] px-1 py-px rounded bg-codex-surface border border-codex-border text-codex-muted truncate max-w-[200px]">
              {message.model}
            </span>
          )}
          <span className="text-[11px] text-codex-muted">{formatTime(message.created_at)}</span>
          {message.user_tag && (
            <span className="text-[10px] px-1.5 py-px rounded-full bg-codex-accent/15 text-codex-accent border border-codex-accent/30">
              {TAG_LABELS[message.user_tag] ?? message.user_tag}
            </span>
          )}
          <button
            onClick={handleCopy}
            className="opacity-0 group-hover/bubble:opacity-100 transition-opacity p-0.5 rounded hover:bg-codex-hover text-codex-muted hover:text-codex-primary"
            title="复制"
          >
            {copied ? <Check size={11} className="text-codex-accent" /> : <Copy size={11} />}
          </button>
        </div>
      )}

      {!isUser && hasSteps && (
        <div className="mb-2">
          <ReasoningProcessCard phases={stepsToPhases(agentSteps)} animateCollapseOnMount={collapseCardOnMount} />
        </div>
      )}

      {!isUser && !hasSteps && hasLegacyReasoning && message.reasoning_content && (
        <ReasoningBlock content={message.reasoning_content} />
      )}

      <div
        className={
          isUser
            ? // User: tinted pill (ChatGPT-style), no border/tail — the bubble
              // exists to let the user scan for their own turns. bg uses the
              // hover token: codex-surface sits only ~Δ7 from codex-bg in
              // every theme, too faint to read as a pill without a border.
              'relative inline-block text-left max-w-[85%] rounded-2xl px-4 py-2.5 text-[14px] leading-relaxed bg-codex-hover text-codex-primary'
            : // Assistant: plain full-width text column aligned with the
              // reasoning card above (no bubble — content is the container).
              'relative w-full text-[14px] leading-relaxed text-codex-primary'
        }
      >
        {isUser ? (
          <>
            {displayContent.trim() && (
              <CollapsibleText
                maxHeight={240}
                gradientFrom="from-codex-hover"
                buttonClassName="mt-1 inline-flex items-center gap-0.5 text-[11px] text-codex-muted hover:text-codex-primary transition-colors"
              >
                <UserText content={displayContent} />
              </CollapsibleText>
            )}
            {message.attachments && (
              <div className="flex flex-wrap gap-2 mt-2">
                {inlineImages.map((att, idx) => (
                  <AttachmentImage
                    key={idx}
                    att={att}
                    alt={att.name || `图片 ${idx + 1}`}
                    slides={inlineImageSlides}
                    index={idx}
                    className="max-w-[120px] max-h-[120px] object-cover rounded-lg border border-codex-border/50"
                  />
                ))}
                {userFiles.map((att, idx) => (
                  <FileAttachmentCard key={`file-${idx}`} att={att} />
                ))}
              </div>
            )}
          </>
        ) : (
          <>
            <div className="prose prose-sm prose-invert max-w-none [&>*:first-child]:mt-0 [overflow-wrap:anywhere]">
              <ReactMarkdown
                remarkPlugins={assistantRemarkPlugins}
                rehypePlugins={assistantRehypePlugins}
                urlTransform={markdownUrlTransform}
                components={assistantMarkdownComponents}
              >
                {normalizedContent}
              </ReactMarkdown>
            </div>
            <ArtifactSection
              artifacts={splitContent.artifacts}
              sessionId={message.session_id}
              messageId={message.id}
            />
            {/* Files this reply sent to the user's chat app (remote IM only). */}
            {message.attachments && outboundFiles.length > 0 && (
              <div className="flex flex-wrap gap-2 mt-2">
                {/* Map the RAW array so `index` matches the ledger entry the
                    retry command addresses. */}
                {parseAttachments(message.attachments).map((att, idx) =>
                  isOutboundFile(att) ? (
                    <FileAttachmentCard
                      key={idx}
                      att={att}
                      sessionId={message.session_id}
                      messageId={message.id}
                      index={idx}
                    />
                  ) : null,
                )}
              </div>
            )}
          </>
        )}

        {!isUser && (message.tokens_in != null || message.tokens_out != null || message.tokens_used != null) && (
          <div className="text-right mt-2 text-[10px] text-codex-muted select-none">
            {formatTokenUsage(message)}
          </div>
        )}
      </div>

      {/* Copy + export + tag buttons under the assistant's bubble */}
      {!isUser && (
        <div className="flex items-center gap-1 mt-1 opacity-0 group-hover/bubble:opacity-100 transition-opacity">
          <button
            onClick={handleCopy}
            className="p-0.5 rounded hover:bg-codex-hover text-codex-muted hover:text-codex-primary"
            title="复制"
          >
            {copied ? <Check size={11} className="text-codex-accent" /> : <Copy size={11} />}
          </button>
          <button
            onClick={handleExportClick}
            disabled={exporting}
            className="p-0.5 rounded hover:bg-codex-hover text-codex-muted hover:text-codex-primary disabled:opacity-40"
            title="导出本轮（用户消息 + 推理过程 + 回复）为 Markdown"
          >
            <Download size={11} />
          </button>
          <div className="relative" onMouseDown={(e) => e.stopPropagation()}>
            <button
              onClick={() => setTagMenuOpen((v) => !v)}
              disabled={tagBusy}
              className="p-0.5 rounded hover:bg-codex-hover text-codex-muted hover:text-codex-primary disabled:opacity-40"
              title="打标（经验/私域知识会搬运到对应存储）"
            >
              <Tag size={11} />
            </button>
            {tagMenuOpen && (
              <div className="absolute left-0 bottom-full mb-1 z-50 min-w-[150px] py-1 rounded-lg border border-codex-border bg-codex-surface shadow-xl">
                {(
                  [
                    ['experience', '标记为经验', '追加到本会话长期记忆'],
                    ['knowledge', '标记为私域知识', '写入知识库'],
                    ['chitchat', '标记为闲聊', '仅打标，不搬运'],
                  ] as const
                ).map(([key, label, hint]) => (
                  <button
                    key={key}
                    onClick={() => handleTag(key)}
                    className="w-full px-3 py-1.5 text-left hover:bg-codex-hover"
                  >
                    <div className="text-[12px] text-codex-primary flex items-center gap-1.5">
                      {message.user_tag === key && <Check size={11} className="text-codex-accent" />}
                      {label}
                    </div>
                    <div className="text-[10px] text-codex-muted">{hint}</div>
                  </button>
                ))}
                {message.user_tag && (
                  <>
                    <div className="my-1 border-t border-codex-border" />
                    <button
                      onClick={() => handleTag(null)}
                      className="w-full px-3 py-1.5 text-left text-[12px] text-codex-secondary hover:bg-codex-hover hover:text-codex-primary"
                    >
                      取消标记
                    </button>
                  </>
                )}
              </div>
            )}
          </div>
        </div>
      )}

      {!isUser && !hasSteps && hasLegacyToolCalls && (
        <div className="mt-3 space-y-2">
          {toolCalls.map((tc) => (
            <ToolCallCard key={tc.id} toolCall={tc} />
          ))}
        </div>
      )}
    </div>
  );

  return (
    <div
      data-msg-id={message.id}
      className={`flex gap-3 group/bubble animate-in fade-in slide-in-from-bottom-1.5 duration-200 rounded-lg transition-shadow ${
        isUser ? 'flex-row-reverse' : 'flex-row'
      } ${highlighted ? 'ring-2 ring-codex-accent/70 bg-codex-accent/5' : ''}`}
    >
      {avatar}
      {content}

      {ctxMenu && (
        <ContextMenu
          x={ctxMenu.x}
          y={ctxMenu.y}
          onClose={() => setCtxMenu(null)}
          items={[
            {
              label: '查看本轮上下文',
              icon: <Layers size={13} />,
              onClick: () => setCtxOpen(true),
            },
          ]}
        />
      )}

      {ctxOpen && <TurnContextDialog message={message} onClose={() => setCtxOpen(false)} />}
      {exportDialogOpen && (
        <ExportTurnDialog onConfirm={(include) => void doExport(include)} onClose={() => setExportDialogOpen(false)} />
      )}
    </div>
  );
}

export const MessageBubble = memo(MessageBubbleInner);
