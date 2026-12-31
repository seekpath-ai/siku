import { useState } from 'react';
import { Brain, ChevronDown, ChevronRight, Wrench } from 'lucide-react';
import type { AgentStep } from '@/lib/types';
import { parseToolCalls } from '@/lib/agentPhases';
import { ToolCallCard } from './ToolCallCard';

interface Props {
  step: AgentStep;
}

export function AgentStepCard({ step }: Props) {
  const [expanded, setExpanded] = useState(false);
  const toolCalls = parseToolCalls(step.tool_calls);
  const hasReasoning = !!step.reasoning_content;

  return (
    <div className="rounded-lg border border-chat-border/70 bg-chat-surface/30 overflow-hidden mb-2">
      <button
        onClick={() => setExpanded(!expanded)}
        className="flex items-center gap-2 w-full px-3 py-2 text-left hover:bg-chat-hover/40 transition-colors"
      >
        <span className="flex items-center justify-center w-5 h-5 rounded-md bg-chat-surface border border-chat-border text-[11px] font-medium text-chat-secondary">
          {step.step_index}
        </span>
        {toolCalls.length > 0 ? (
          <Wrench size={14} className="text-chat-indicator" />
        ) : (
          <Brain size={14} className="text-chat-indicator" />
        )}
        <span className="text-[12px] font-medium text-chat-secondary">
          {toolCalls.length > 0
            ? `调用 ${toolCalls.length} 个工具`
            : hasReasoning
              ? '思考过程'
              : '推理步骤'}
        </span>
        {expanded ? (
          <ChevronDown size={14} className="ml-auto text-chat-muted" />
        ) : (
          <ChevronRight size={14} className="ml-auto text-chat-muted" />
        )}
      </button>

      {expanded && (
        <div className="px-3 py-2 border-t border-chat-border/50 space-y-3">
          {hasReasoning && (
            <div>
              <p className="text-[11px] text-chat-muted mb-1">思考：</p>
              <pre className="text-[12px] leading-relaxed whitespace-pre-wrap text-chat-secondary font-mono bg-chat-surface/50 rounded-md p-2 border border-chat-border/50">
                {step.reasoning_content}
              </pre>
            </div>
          )}

          {toolCalls.length > 0 && (
            <div className="space-y-2">
              <p className="text-[11px] text-chat-muted">工具调用：</p>
              {toolCalls.map((tc) => (
                <ToolCallCard key={tc.id} toolCall={tc} />
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
