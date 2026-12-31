import { useState } from 'react';
import { Brain, ChevronDown, ChevronRight, MessageSquareText, Wrench } from 'lucide-react';
import type { AgentPhase } from '@/lib/types';
import { ToolCallCard } from './ToolCallCard';

interface Props {
  phase: AgentPhase;
  streaming?: boolean;
}

export function AgentPhaseCard({ phase, streaming }: Props) {
  const [expanded, setExpanded] = useState(streaming || false);

  // 过程叙述（tool 轮的可见文本）：直接展示，无需折叠——它本就是模型
  // 想让用户看到的话，只是不属于最终回复。
  if (phase.kind === 'narration') {
    return (
      <div className="rounded-lg border border-chat-border/50 bg-chat-surface/20 px-3 py-2 mb-2">
        <div className="flex items-center gap-2 mb-1">
          <MessageSquareText size={12} className="text-chat-muted" />
          <span className="text-[11px] text-chat-muted">第 {phase.step_index} 轮 · 过程叙述</span>
        </div>
        <p className="text-[12px] leading-relaxed text-chat-secondary whitespace-pre-wrap [overflow-wrap:anywhere]">
          {phase.content}
        </p>
      </div>
    );
  }

  if (phase.kind === 'reasoning') {
    return (
      <div className="rounded-lg border border-chat-border/70 bg-chat-surface/30 overflow-hidden mb-2">
        <button
          onClick={() => setExpanded(!expanded)}
          className="flex items-center gap-2 w-full px-3 py-2 text-left hover:bg-chat-hover/40 transition-colors"
        >
          <span className="flex items-center justify-center w-5 h-5 rounded-md bg-chat-surface border border-chat-border text-[11px] font-medium text-chat-secondary">
            {phase.step_index}
          </span>
          <Brain size={14} className="text-chat-indicator" />
          <span className="text-[12px] font-medium text-chat-secondary">思考过程</span>
          {streaming && (
            <span className="ml-auto flex items-center gap-1.5">
              <span className="w-1.5 h-1.5 rounded-full bg-chat-accent animate-pulse" />
              <span className="text-[11px] text-chat-muted">进行中</span>
            </span>
          )}
          <span className="ml-auto flex items-center">
            {expanded ? (
              <ChevronDown size={14} className="text-chat-muted" />
            ) : (
              <ChevronRight size={14} className="text-chat-muted" />
            )}
          </span>
        </button>

        {expanded && (
          <div className="px-3 py-2 border-t border-chat-border/50">
            <pre className="text-[12px] leading-relaxed whitespace-pre-wrap text-chat-secondary font-mono bg-chat-surface/50 rounded-md p-2 border border-chat-border/50">
              {phase.content}
            </pre>
          </div>
        )}
      </div>
    );
  }

  return (
    <div className="rounded-lg border border-chat-border/70 bg-chat-surface/30 overflow-hidden mb-2">
      <button
        onClick={() => setExpanded(!expanded)}
        className="flex items-center gap-2 w-full px-3 py-2 text-left hover:bg-chat-hover/40 transition-colors"
      >
        <span className="flex items-center justify-center w-5 h-5 rounded-md bg-chat-surface border border-chat-border text-[11px] font-medium text-chat-secondary">
          {phase.step_index}
        </span>
        <Wrench size={14} className="text-chat-indicator" />
        <span className="text-[12px] font-medium text-chat-secondary">
          调用工具: {phase.toolCall.name}
        </span>
        {streaming && phase.toolCall.status !== 'completed' && phase.toolCall.status !== 'error' && (
          <span className="ml-auto flex items-center gap-1.5">
            <span className="w-1.5 h-1.5 rounded-full bg-chat-accent animate-pulse" />
            <span className="text-[11px] text-chat-muted">进行中</span>
          </span>
        )}
        <span className="ml-auto flex items-center">
          {expanded ? (
            <ChevronDown size={14} className="text-chat-muted" />
          ) : (
            <ChevronRight size={14} className="text-chat-muted" />
          )}
        </span>
      </button>

      {expanded && (
        <div className="px-3 py-2 border-t border-chat-border/50">
          <ToolCallCard toolCall={phase.toolCall} />
        </div>
      )}
    </div>
  );
}
