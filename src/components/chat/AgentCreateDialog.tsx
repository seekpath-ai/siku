import { Select } from '@/components/ui/Select';
import { useState, useEffect } from 'react';
import { X, Bot, FolderOpen } from 'lucide-react';
import type { ApprovalConfig, LlmProvider } from '@/lib/types';
import { LlmConfigFields } from './LlmConfigFields';
import { ToolPicker } from './ToolPicker';
import { defaultLlmBlock } from '@/lib/llm-presets';
import { DEFAULT_TOOLS, isAllToolsSelected } from '@/lib/agent-tools';
import { settingsAppGet, llmProviderList } from '@/lib/tauri';
import { pickDirectory } from '@/lib/pickDirectory';
import { useDialog } from '@/hooks/useDialog';
import { notify } from '@/lib/notify';
import { Modal } from '@/components/ui/Modal';

interface Props {
  onClose: () => void;
  /** Project directory offered as the "项目目录" write dir. */
  projectPath?: string;
  onCreate: (input: {
    title: string;
    systemPrompt?: string;
    tools: string[] | null;
    projectId?: string;
    workingDir: string | null;
    visionProviderId: string | null;
    webProxy: string | null;
    llmProviderIds: string[];
    llmModels: { provider: string; model: string; api_key: string; base_url: string }[];
    approvalConfig: ApprovalConfig;
    maxLoops: number;
    /** Per-round output cap; undefined = follow the model config. */
    maxTokens?: number;
    /** Conversation context truncation budget. */
    contextBudget: number;
    maxMemoryRounds: number;
    memoryDir?: string;
    skillsDir?: string;
  }) => Promise<void>;
}

const APPROVAL_OPTIONS: { value: ApprovalConfig['mode']; label: string }[] = [
  { value: 'auto', label: '自动（始终批准）' },
  { value: 'auto_expire_time', label: '时间窗口内自动批准' },
  { value: 'auto_by_rules', label: '白名单自动批准' },
  { value: 'manual', label: '手动（始终询问）' },
  { value: 'manual_all', label: '严格（读写均询问）' },
];

export function AgentCreateDialog({ onClose, onCreate, projectPath }: Props) {
  const { alert } = useDialog();
  const [name, setName] = useState('');
  const [persona, setPersona] = useState('');
  const [tools, setTools] = useState<string[]>(DEFAULT_TOOLS);
  const [providers, setProviders] = useState<LlmProvider[]>([]);
  const [selectedProviderId, setSelectedProviderId] = useState<string>('');
  const [useCustomLlm, setUseCustomLlm] = useState(false);
  const [customLlm, setCustomLlm] = useState(defaultLlmBlock());
  // New agents are project-less by default, so no write dir is specified here
  // (relative writes then land in the session's automatic workspace; the user
  // can bind a project later and re-point it).
  const [workingDirMode, setWorkingDirMode] = useState<'project' | 'full'>('full');
  const [visionProviderId, setVisionProviderId] = useState('');
  const [webProxy, setWebProxy] = useState('');
  const [approvalMode, setApprovalMode] = useState<ApprovalConfig['mode']>('auto');
  const [expireSec, setExpireSec] = useState(60);
  const [whitelist, setWhitelist] = useState('');
  const [maxLoops, setMaxLoops] = useState(100);
  /** Per-round output cap; '' = follow the model config. */
  const [maxTokens, setMaxTokens] = useState('');
  const [contextBudget, setContextBudget] = useState(0);
  const [maxMemoryRounds, setMaxMemoryRounds] = useState(10);
  const [memoryDir, setMemoryDir] = useState('');
  const [skillsDir, setSkillsDir] = useState('');
  const [creating, setCreating] = useState(false);
  const [loading, setLoading] = useState(true);

  useEffect(() => {
    Promise.all([settingsAppGet(), llmProviderList()])
      .then(([s, list]) => {
        setProviders(list);
        setSelectedProviderId(list.find((p) => p.is_default)?.id ?? list[0]?.id ?? '');
        setApprovalMode(s.default_approval.mode);
        setExpireSec(s.default_approval.expire_sec ?? 60);
        setWhitelist((s.default_approval.whitelist ?? []).join(', '));
        setMaxLoops(s.default_max_loops);
        setContextBudget(s.default_context_budget);
        setMaxMemoryRounds(s.default_max_memory_rounds);
      })
      .catch(() => {})
      .finally(() => setLoading(false));
  }, []);

  const approvalConfig: ApprovalConfig = {
    mode: approvalMode,
    expire_sec: approvalMode === 'auto_expire_time' || approvalMode === 'manual' ? expireSec : undefined,
    whitelist: approvalMode === 'auto_by_rules' ? whitelist.split(/[,\n]/).map((s) => s.trim()).filter(Boolean) : undefined,
  };

  const handleCreate = async () => {
    if (!name.trim()) return;
    if (!useCustomLlm && !selectedProviderId) {
      notify('请选择一个模型提供商，或开启自定义 LLM', 'warning');
      return;
    }
    setCreating(true);
    try {
      await onCreate({
        title: name.trim(),
        systemPrompt: persona.trim() || undefined,
        tools: isAllToolsSelected(tools) ? null : tools,
        projectId: undefined,
        workingDir: workingDirMode === 'project' ? (projectPath ?? null) : null,
        visionProviderId: visionProviderId || null,
        webProxy: webProxy.trim() || null,
        llmProviderIds: useCustomLlm ? [] : [selectedProviderId],
        llmModels: useCustomLlm ? [customLlm] : [],
        approvalConfig,
        maxLoops,
        maxTokens: maxTokens.trim() ? parseInt(maxTokens, 10) : undefined,
        contextBudget,
        maxMemoryRounds,
        memoryDir: memoryDir.trim() || undefined,
        skillsDir: skillsDir.trim() || undefined,
      });
      onClose();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      await alert(`创建失败: ${msg}`, { title: '创建智能体失败', kind: 'error' });
    } finally {
      setCreating(false);
    }
  };

  if (loading) {
    return (
      <Modal backdropClassName="bg-black/60">
        <div className="p-6 rounded-2xl bg-chat-surface border border-chat-border text-chat-secondary text-sm">
          加载中...
        </div>
      </Modal>
    );
  }

  return (
    <Modal onClose={onClose} backdropClassName="bg-black/60">
      <div className="w-[520px] max-w-[95vw] max-h-[85vh] flex flex-col rounded-2xl bg-chat-surface border border-chat-border shadow-2xl">
        <div className="flex items-center justify-between px-6 py-4 border-b border-chat-border">
          <div className="flex items-center gap-2">
            <Bot size={18} className="text-chat-indicator" />
            <h3 className="text-base font-semibold text-chat-primary">新建智能体</h3>
          </div>
          <button onClick={onClose} className="text-chat-muted hover:text-chat-primary">
            <X size={18} />
          </button>
        </div>

        <div className="flex-1 overflow-y-auto px-6 py-4 space-y-4">
          <div className="space-y-1.5">
            <label className="text-xs text-chat-muted">
              智能体名称 <span className="text-danger">*</span>
            </label>
            <input
              autoFocus
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="例如：开发助手、部署、代码审查"
              className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
            />
          </div>

          <div className="space-y-1.5">
            <label className="text-xs text-chat-muted">角色 / 系统提示词</label>
            <textarea
              value={persona}
              onChange={(e) => setPersona(e.target.value)}
              placeholder="描述此智能体的职责和行为方式..."
              rows={3}
              className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus resize-none"
            />
          </div>

          <div className="space-y-1.5">
            <label className="text-xs text-chat-muted">工具</label>
            <ToolPicker value={tools} onChange={setTools} />
          </div>

          <div className="space-y-2 border-t border-chat-border pt-3">
            <div className="flex items-center justify-between">
              <h4 className="text-xs font-semibold text-chat-muted uppercase tracking-wide">LLM 模型</h4>
              <label className="flex items-center gap-1.5 text-xs text-chat-secondary cursor-pointer">
                <input
                  type="checkbox"
                  checked={useCustomLlm}
                  onChange={(e) => setUseCustomLlm(e.target.checked)}
                  className="rounded border-chat-border bg-chat-bg text-chat-indicator"
                />
                自定义
              </label>
            </div>

            {!useCustomLlm ? (
              <Select
                value={selectedProviderId}
                onChange={(e) => setSelectedProviderId(e.target.value)}
                className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
              >
                {providers.map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.name} ({p.provider}/{p.model})
                  </option>
                ))}
              </Select>
            ) : (
              <LlmConfigFields
                config={customLlm}
                onChange={(partial) => setCustomLlm((prev) => ({ ...prev, ...partial }))}
                apiKeyOptional
              />
            )}
          </div>

          <div className="space-y-2 border-t border-chat-border pt-3">
            <h4 className="text-xs font-semibold text-chat-muted uppercase tracking-wide">写入目录（相对路径默认落点）</h4>
            <Select
              value={workingDirMode}
              onChange={(e) => setWorkingDirMode(e.target.value as 'project' | 'full')}
              className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
            >
              <option value="project" disabled={!projectPath}>
                {projectPath ? `项目目录：${projectPath}` : '项目目录（未绑定项目，不可用）'}
              </option>
              <option value="full">不指定（用会话工作区）</option>
            </Select>
            <p className="text-[11px] text-chat-muted">
              写入目录只是相对路径的默认落点，不是沙箱：绝对路径可以指向任意位置；落在该目录之外的写入会在审批卡上高亮提醒。
            </p>
            <p className="text-[11px] text-chat-muted">
              未指定时，文件写入会落在该会话的自动工作区（可在会话配置里查看、打开或清空）。
            </p>
          </div>

          <div className="space-y-1.5">
            <label className="text-xs text-chat-muted">网络代理（可选，留空用全局）</label>
            <input
              type="text"
              value={webProxy}
              onChange={(e) => setWebProxy(e.target.value)}
              placeholder="如 http://127.0.0.1:7890"
              className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
            />
            <p className="text-[11px] text-chat-muted">仅用于本智能体的 web_search / web_fetch，不影响全局设置。</p>
          </div>

          <div className="space-y-1.5">
            <label className="text-xs text-chat-muted">多模态模型（可选）</label>
            <Select
              value={visionProviderId}
              onChange={(e) => setVisionProviderId(e.target.value)}
              className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
            >
              <option value="">无（不启用图片理解）</option>
              {providers
                .filter((p) => p.is_vision)
                .map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.name} ({p.provider}/{p.model})
                  </option>
                ))}
            </Select>
            {providers.filter((p) => p.is_vision).length === 0 && (
              <p className="text-[11px] text-chat-muted">
                暂无多模态模型，可在「设置 → 模型提供商」中将模型标记为多模态。
              </p>
            )}
          </div>

          <div className="space-y-2 border-t border-chat-border pt-3">
            <h4 className="text-xs font-semibold text-chat-muted uppercase tracking-wide">审批模式</h4>
            <Select
              value={approvalMode}
              onChange={(e) => setApprovalMode(e.target.value as ApprovalConfig['mode'])}
              className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
            >
              {APPROVAL_OPTIONS.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </Select>
            {approvalMode === 'auto_expire_time' && (
              <div className="space-y-1">
                <label className="text-xs text-chat-muted">过期秒数</label>
                <input
                  type="number"
                  value={expireSec}
                  onChange={(e) => setExpireSec(parseInt(e.target.value) || 0)}
                  className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
                />
              </div>
            )}
            {approvalMode === 'auto_by_rules' && (
              <div className="space-y-1">
                <label className="text-xs text-chat-muted">白名单（逗号或换行分隔）</label>
                <textarea
                  value={whitelist}
                  onChange={(e) => setWhitelist(e.target.value)}
                  placeholder={`例如:\nfile_read\nnote_read\npaper_search`}
                  rows={3}
                  className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus resize-none"
                />
              </div>
            )}
          </div>

          <div className="grid grid-cols-2 sm:grid-cols-4 gap-3 border-t border-chat-border pt-3">
            <div className="space-y-1">
              <label className="text-xs text-chat-muted">最大推理轮次</label>
              <input
                type="number"
                value={maxLoops}
                onChange={(e) => setMaxLoops(parseInt(e.target.value) || 0)}
                className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
              />
            </div>
            <div className="space-y-1">
              <label className="text-xs text-chat-muted">单轮词元输出上限</label>
              <input
                type="number"
                value={maxTokens}
                placeholder="跟随模型"
                onChange={(e) => setMaxTokens(e.target.value)}
                className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
              />
            </div>
            <div className="space-y-1">
              <label className="text-xs text-chat-muted">上下文限制</label>
              <input
                type="number"
                value={contextBudget}
                onChange={(e) => setContextBudget(parseInt(e.target.value) || 0)}
                className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
              />
            </div>
            <div className="space-y-1">
              <label className="text-xs text-chat-muted">最大记忆轮数</label>
              <input
                type="number"
                value={maxMemoryRounds}
                onChange={(e) => setMaxMemoryRounds(parseInt(e.target.value) || 0)}
                className="w-full bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
              />
            </div>
          </div>

          <div className="space-y-3 border-t border-chat-border pt-3">
            <h4 className="text-xs font-semibold text-chat-muted uppercase tracking-wide">存储路径</h4>
            <DirField
              label="记忆目录"
              value={memoryDir}
              onChange={setMemoryDir}
              placeholder="留空使用智能体默认值"
            />
            <DirField
              label="技能目录"
              value={skillsDir}
              onChange={setSkillsDir}
              placeholder="留空使用智能体默认值"
            />
          </div>
        </div>

        <div className="flex justify-end gap-3 px-6 py-4 border-t border-chat-border">
          <button
            onClick={onClose}
            className="px-4 py-2 rounded-lg border border-chat-border text-sm text-chat-secondary hover:bg-chat-hover"
          >
            取消
          </button>
          <button
            onClick={handleCreate}
            disabled={creating || !name.trim()}
            className="px-4 py-2 rounded-lg bg-primary text-primary-foreground text-sm font-semibold hover:bg-primary-hover disabled:opacity-50"
          >
            {creating ? '创建中...' : '创建智能体'}
          </button>
        </div>
      </div>
    </Modal>
  );
}

function DirField({
  label,
  value,
  onChange,
  placeholder,
}: {
  label: string;
  value: string;
  onChange: (v: string) => void;
  placeholder?: string;
}) {
  const handlePick = async () => {
    const selected = await pickDirectory(value);
    if (selected) onChange(selected);
  };

  return (
    <div className="space-y-1.5">
      <label className="text-xs text-chat-muted">{label}</label>
      <div className="flex items-center gap-2">
        <input
          type="text"
          value={value}
          placeholder={placeholder}
          onChange={(e) => onChange(e.target.value)}
          className="flex-1 bg-chat-bg border border-chat-border rounded-lg px-3 py-2 text-sm text-chat-primary outline-none focus:border-focus"
        />
        <button
          onClick={handlePick}
          className="flex items-center gap-1 px-2.5 py-2 rounded-lg border border-chat-border text-chat-secondary hover:bg-chat-hover"
          title="选择文件夹"
        >
          <FolderOpen size={14} />
        </button>
      </div>
    </div>
  );
}
