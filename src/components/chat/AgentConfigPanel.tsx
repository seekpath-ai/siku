import { Select } from '@/components/ui/Select';
import { useState, useEffect } from 'react';
import { X, Bot, FolderOpen, Copy, Check, Trash2 } from 'lucide-react';
import type { AgentSession, ApprovalConfig, LlmConfigBlock, LlmProvider } from '@/lib/types';
import { LlmConfigFields } from './LlmConfigFields';
import { ToolPicker } from './ToolPicker';
import { defaultLlmBlock } from '@/lib/llm-presets';
import {
  agentSessionWorkspace,
  agentSessionWorkspaceClear,
  llmProviderList,
  revealInFileManager,
  settingsGetMemoryDir,
  settingsGetSkillsDir,
  skillsList,
  type SkillInfo,
} from '@/lib/tauri';
import { pickDirectory } from '@/lib/pickDirectory';
import { ALL_TOOL_KEYS, isAllToolsSelected } from '@/lib/agent-tools';
import { useProjectStore } from '@/stores/projectStore';
import { Modal } from '@/components/ui/Modal';
import { notify } from '@/lib/notify';
import { useDialogStore } from '@/stores/dialogStore';

interface Props {
  agent: AgentSession;
  onClose: () => void;
  onSave: (sessionId: string, input: {
    title: string;
    systemPrompt?: string;
    /** Explicit subset; null = all built-in tools (future-proof). */
    tools: string[] | null;
    /** Project binding; null = unbind. */
    projectId: string | null;
    workingDir: string | null;
    visionProviderId: string | null;
    webProxy: string | null;
    llmProviderIds: string[];
    llmModels: LlmConfigBlock[];
    approvalConfig: ApprovalConfig;
    maxLoops: number;
    /** Per-round output cap; undefined = follow the model config. */
    maxTokens?: number;
    /** Conversation context truncation budget. */
    contextBudget: number;
    maxMemoryRounds: number;
    memoryDir?: string;
    skillsDir?: string;
    /** Skills mounted on this session; undefined = leave untouched. */
    selectedSkills?: string[];
  }) => Promise<void>;
}

const APPROVAL_OPTIONS: { value: ApprovalConfig['mode']; label: string }[] = [
  { value: 'auto', label: '自动（始终批准）' },
  { value: 'auto_expire_time', label: '时间窗口内自动批准' },
  { value: 'auto_by_rules', label: '白名单自动批准' },
  { value: 'manual', label: '手动（始终询问）' },
  { value: 'manual_all', label: '严格（读写均询问）' },
];

export function AgentConfigPanel({ agent, onClose, onSave }: Props) {
  const [providers, setProviders] = useState<LlmProvider[]>([]);
  const [name, setName] = useState(agent.title);
  const [persona, setPersona] = useState(agent.system_prompt || '');
  const [tools, setTools] = useState<string[]>(agent.tools_enabled ?? ALL_TOOL_KEYS);
  const [selectedProviderId, setSelectedProviderId] = useState<string>('');
  const [useCustomLlm, setUseCustomLlm] = useState(false);
  const [customLlm, setCustomLlm] = useState<LlmConfigBlock>(defaultLlmBlock());
  const [workingDirMode, setWorkingDirMode] = useState<'project' | 'full'>(
    agent.working_dir ? 'project' : 'full'
  );
  /** '' = 不绑定项目。 */
  const [projectId, setProjectId] = useState<string>(agent.project_id ?? '');
  const projects = useProjectStore((s) => s.projects);
  /** Path of the currently selected project binding (the "项目目录" write dir). */
  const boundProjectPath = projectId
    ? projects.find((p) => p.id === projectId)?.path ?? null
    : null;
  const [visionProviderId, setVisionProviderId] = useState(agent.vision_provider_id ?? '');
  const [webProxy, setWebProxy] = useState(agent.web_proxy ?? '');
  const [approvalMode, setApprovalMode] = useState<ApprovalConfig['mode']>(agent.approval_config?.mode || 'auto');
  const [expireSec, setExpireSec] = useState(agent.approval_config?.expire_sec ?? 60);
  const [whitelist, setWhitelist] = useState((agent.approval_config?.whitelist || []).join(', '));
  const [maxLoops, setMaxLoops] = useState(agent.max_loops ?? 100);
  /** Per-round output cap; '' = follow the model config. */
  const [maxTokens, setMaxTokens] = useState(agent.max_tokens?.toString() ?? '');
  const [contextBudget, setContextBudget] = useState(agent.context_budget ?? 0);
  const [maxMemoryRounds, setMaxMemoryRounds] = useState(agent.max_memory_rounds ?? 10);
  const [memoryDir, setMemoryDir] = useState(agent.memory_dir ?? '');
  const [skillsDir, setSkillsDir] = useState(agent.skills_dir ?? '');
  // Device-level effective paths, shown in the fields when the session has no
  // custom override so the user can see (and copy) where files actually live.
  const [defaultMemoryDir, setDefaultMemoryDir] = useState('');
  const [defaultSkillsDir, setDefaultSkillsDir] = useState('');
  useEffect(() => {
    settingsGetMemoryDir().then(setDefaultMemoryDir).catch(() => {});
    settingsGetSkillsDir().then(setDefaultSkillsDir).catch(() => {});
  }, []);
  /** Absolute path of the automatic per-session workspace, resolved on demand
   *  (only while the "不指定" mode is selected). null = not fetched yet or the
   *  backend could not provide it. */
  const [workspacePath, setWorkspacePath] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [workspaceError, setWorkspaceError] = useState<string | null>(null);
  /** Skills mounted on this session (per-session plugins). */
  const [selectedSkills, setSelectedSkills] = useState<string[]>(agent.selected_skills ?? []);
  const [availableSkills, setAvailableSkills] = useState<SkillInfo[]>([]);
  const [saving, setSaving] = useState(false);
  const [loading, setLoading] = useState(true);

  useEffect(() => {
    llmProviderList()
      .then((list) => {
        setProviders(list);
        // Heuristic: if agent has embedded llm_models, treat as custom.
        // A pool reference OUTRANKS the inline block at runtime (and legacy
        // sessions can carry both), so only count inline-only sessions as
        // custom — otherwise the panel shows a dead inline config while the
        // pool model is the one actually serving.
        const hasCustom =
          (agent.llm_models?.length ?? 0) > 0 && !(agent.llm_provider_ids?.length);
        setUseCustomLlm(hasCustom);
        setCustomLlm(agent.llm_models?.[0] ?? defaultLlmBlock());
        // If not custom, restore the provider this agent actually uses —
        // llm_provider_ids IS stored on the session (falling back to the
        // global default only for legacy sessions without one). Showing the
        // default here regardless made every non-custom agent LOOK like it
        // used the global default even after the user picked another model.
        const stored = agent.llm_provider_ids?.[0];
        const valid = stored && list.some((p) => p.id === stored) ? stored : undefined;
        setSelectedProviderId(valid ?? list.find((p) => p.is_default)?.id ?? list[0]?.id ?? '');
      })
      .catch(() => {})
      .finally(() => setLoading(false));
  }, [agent]);

  useEffect(() => {
    setName(agent.title);
    setPersona(agent.system_prompt || '');
    setTools(agent.tools_enabled ?? ALL_TOOL_KEYS);
    setProjectId(agent.project_id ?? '');
    setApprovalMode(agent.approval_config?.mode || 'auto');
    setExpireSec(agent.approval_config?.expire_sec ?? 60);
    setWhitelist((agent.approval_config?.whitelist || []).join(', '));
    setMaxLoops(agent.max_loops ?? 100);
    setMaxTokens(agent.max_tokens?.toString() ?? '');
    setContextBudget(agent.context_budget ?? 0);
    setMaxMemoryRounds(agent.max_memory_rounds ?? 10);
    setMemoryDir(agent.memory_dir ?? '');
    setSkillsDir(agent.skills_dir ?? '');
    setSelectedSkills(agent.selected_skills ?? []);
  }, [agent]);

  // Skill library for the mount checkboxes (per-session plugins).
  useEffect(() => {
    skillsList()
      .then(setAvailableSkills)
      .catch(() => {});
  }, []);

  // The automatic session workspace is resolved server-side, so only ask while
  // the user actually has that mode selected. A failure (older backend without
  // the command, unreadable app data dir) must not break the panel: it degrades
  // to an explanatory line with the buttons disabled.
  useEffect(() => {
    if (workingDirMode !== 'full') {
      setWorkspacePath(null);
      setWorkspaceError(null);
      return;
    }
    let cancelled = false;
    agentSessionWorkspace(agent.id)
      .then((path) => {
        if (cancelled) return;
        setWorkspacePath(path);
        setWorkspaceError(null);
      })
      .catch(() => {
        if (cancelled) return;
        setWorkspacePath(null);
        setWorkspaceError('无法获取会话工作区路径（后端命令不可用或目录不可读）');
      });
    return () => {
      cancelled = true;
    };
  }, [workingDirMode, agent.id]);

  const handleOpenWorkspace = () => {
    if (!workspacePath) return;
    revealInFileManager(workspacePath).catch((err) => {
      setWorkspaceError(`打开工作区失败: ${err}`);
    });
  };

  const handleCopyWorkspace = () => {
    if (!workspacePath) return;
    navigator.clipboard
      .writeText(workspacePath)
      .then(() => {
        setCopied(true);
        setTimeout(() => setCopied(false), 1500);
      })
      .catch(() => {
        setWorkspaceError('复制失败：剪贴板不可用');
      });
  };

  const handleClearWorkspace = async () => {
    if (!workspacePath) return;
    const ok = await useDialogStore.getState().confirm(
      `清空该会话工作区？\n\n${workspacePath}\n\n其中的文件会被永久删除，无法恢复。`,
      { title: '清空工作区', danger: true }
    );
    if (!ok) return;
    try {
      await agentSessionWorkspaceClear(agent.id);
    } catch (err) {
      useDialogStore.getState().alert(`清空会话工作区失败: ${err}`, { kind: 'error' });
    }
  };

  const approvalConfig: ApprovalConfig = {
    mode: approvalMode,
    expire_sec: approvalMode === 'auto_expire_time' || approvalMode === 'manual' ? expireSec : undefined,
    whitelist: approvalMode === 'auto_by_rules' ? whitelist.split(/[,\n]/).map((s) => s.trim()).filter(Boolean) : undefined,
  };

  const handleSave = async () => {
    if (!useCustomLlm && !selectedProviderId) {
      notify('请选择一个模型提供商，或开启自定义 LLM', 'warning');
      return;
    }
    setSaving(true);
    try {
      await onSave(agent.id, {
        title: name.trim(),
        systemPrompt: persona.trim() || undefined,
        // 全选时存 null（= 全部工具），后续版本新增工具自动生效，
        // 不再冻结为创建时的清单。
        tools: isAllToolsSelected(tools) ? null : tools,
        projectId: projectId || null,
        // Write directory: the bound project's folder wins over whatever the
        // session had before; "不指定" stays null (backend then uses the
        // per-session workspace).
        workingDir: workingDirMode === 'project' ? (boundProjectPath ?? agent.working_dir ?? null) : null,
        visionProviderId: visionProviderId || null,
        webProxy: webProxy.trim() || null,
        llmProviderIds: useCustomLlm ? [] : [selectedProviderId],
        llmModels: useCustomLlm ? [customLlm] : [],
        approvalConfig,
        maxLoops,
        maxTokens: maxTokens.trim() ? parseInt(maxTokens, 10) : undefined,
        contextBudget,
        maxMemoryRounds,
        memoryDir: dirOverrideForSave(memoryDir, defaultMemoryDir),
        skillsDir: dirOverrideForSave(skillsDir, defaultSkillsDir),
        selectedSkills,
      });
      onClose();
    } catch (err) {
      useDialogStore.getState().alert(`保存失败: ${err}`, { kind: 'error' });
    } finally {
      setSaving(false);
    }
  };

  if (loading) {
    return (
      <Modal backdropClassName="bg-black/60">
        <div className="p-6 rounded-2xl bg-codex-surface border border-codex-border text-codex-secondary text-sm">
          加载中...
        </div>
      </Modal>
    );
  }

  return (
    <Modal onClose={onClose} backdropClassName="bg-black/60">
      <div className="w-[520px] max-w-[95vw] max-h-[85vh] flex flex-col rounded-2xl bg-codex-surface border border-codex-border shadow-2xl">
        <div className="flex items-center justify-between px-6 py-4 border-b border-codex-border">
          <div className="flex items-center gap-2">
            <Bot size={18} className="text-codex-accent" />
            <h3 className="text-base font-semibold text-codex-primary">
              智能体配置: {agent.title}
            </h3>
          </div>
          <button onClick={onClose} className="text-codex-muted hover:text-codex-primary">
            <X size={18} />
          </button>
        </div>

        <div className="flex-1 overflow-y-auto px-6 py-4 space-y-4">
          <div className="space-y-1.5">
            <label className="text-xs text-codex-muted">智能体名称</label>
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
            />
          </div>

          <div className="space-y-1.5">
            <label className="text-xs text-codex-muted">系统提示词</label>
            <textarea
              value={persona}
              onChange={(e) => setPersona(e.target.value)}
              placeholder="留空使用角色设定/默认值"
              rows={3}
              className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light resize-none"
            />
          </div>

          <div className="space-y-2 border-t border-codex-border pt-3">
            <div className="flex items-center justify-between">
              <h4 className="text-xs font-semibold text-codex-muted uppercase tracking-wide">LLM 模型</h4>
              <label className="flex items-center gap-1.5 text-xs text-codex-secondary cursor-pointer">
                <input
                  type="checkbox"
                  checked={useCustomLlm}
                  onChange={(e) => setUseCustomLlm(e.target.checked)}
                  className="rounded border-codex-border bg-codex-bg text-codex-accent"
                />
                自定义
              </label>
            </div>

            {!useCustomLlm ? (
              <Select
                value={selectedProviderId}
                onChange={(e) => setSelectedProviderId(e.target.value)}
                className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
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

          <div className="space-y-1.5">
            <label className="text-xs text-codex-muted">工具</label>
            <ToolPicker value={tools} onChange={setTools} />
          </div>

          <div className="space-y-1.5">
            <label className="text-xs text-codex-muted">所属项目</label>
            <Select
              value={projectId}
              onChange={(e) => {
                const pid = e.target.value;
                setProjectId(pid);
                // Binding a project re-points the write dir at its folder;
                // unbinding leaves the current working-dir mode untouched.
                if (pid) setWorkingDirMode('project');
              }}
              className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
            >
              <option value="">不绑定项目</option>
              {projects.map((p) => (
                <option key={p.id} value={p.id}>
                  {p.name}（{p.path}）
                </option>
              ))}
            </Select>
          </div>

          <div className="space-y-1.5">
            <label className="text-xs text-codex-muted">写入目录（相对路径默认落点）</label>
            <Select
              value={workingDirMode}
              onChange={(e) => setWorkingDirMode(e.target.value as 'project' | 'full')}
              className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
            >
              <option value="project" disabled={!boundProjectPath && !agent.working_dir}>
                项目目录：{boundProjectPath ?? agent.working_dir ?? '未绑定项目'}
              </option>
              <option value="full">不指定（用会话工作区）</option>
            </Select>
            {workingDirMode === 'full' && (
              <div className="rounded-lg border border-codex-border bg-codex-bg px-3 py-2 space-y-1.5">
                <div className="flex items-center justify-between gap-2">
                  <span className="text-[11px] text-codex-muted shrink-0">会话工作区</span>
                  <div className="flex items-center gap-1.5">
                    <button
                      type="button"
                      onClick={handleOpenWorkspace}
                      disabled={!workspacePath}
                      title="在文件管理器中打开该目录"
                      className="flex items-center gap-1 px-2 py-1 rounded-md border border-codex-border text-[11px] text-codex-secondary hover:bg-codex-hover hover:text-codex-primary transition-colors disabled:opacity-50 disabled:hover:bg-transparent"
                    >
                      <FolderOpen size={11} />
                      打开
                    </button>
                    <button
                      type="button"
                      onClick={handleCopyWorkspace}
                      disabled={!workspacePath}
                      title="复制绝对路径"
                      className="flex items-center gap-1 px-2 py-1 rounded-md border border-codex-border text-[11px] text-codex-secondary hover:bg-codex-hover hover:text-codex-primary transition-colors disabled:opacity-50 disabled:hover:bg-transparent"
                    >
                      {copied ? <Check size={11} className="text-codex-accent" /> : <Copy size={11} />}
                      {copied ? '已复制' : '复制'}
                    </button>
                    <button
                      type="button"
                      onClick={handleClearWorkspace}
                      disabled={!workspacePath}
                      title="删除该会话工作区里的文件"
                      className="flex items-center gap-1 px-2 py-1 rounded-md border border-codex-border text-[11px] text-danger hover:bg-codex-hover transition-colors disabled:opacity-50 disabled:hover:bg-transparent"
                    >
                      <Trash2 size={11} />
                      清空
                    </button>
                  </div>
                </div>
                <p className="font-mono text-[11px] text-codex-secondary break-all">
                  {workspacePath ?? '（正在获取…）'}
                </p>
                {workspaceError && <p className="text-[11px] text-danger">{workspaceError}</p>}
              </div>
            )}
            <p className="text-[11px] text-codex-muted">
              写入目录只是相对路径的默认落点，不是沙箱：绝对路径可以指向任意位置；落在该目录之外的写入会在审批卡上高亮提醒。
            </p>
          </div>

          <div className="space-y-1.5">
            <label className="text-xs text-codex-muted">多模态模型（可选）</label>
            <Select
              value={visionProviderId}
              onChange={(e) => setVisionProviderId(e.target.value)}
              className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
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
          </div>

          <div className="space-y-1.5">
            <label className="text-xs text-codex-muted">网络代理（可选，留空用全局）</label>
            <input
              type="text"
              value={webProxy}
              onChange={(e) => setWebProxy(e.target.value)}
              placeholder="如 http://127.0.0.1:7890"
              className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
            />
            <p className="text-[11px] text-codex-muted">仅用于本智能体的 web_search / web_fetch，不影响全局设置。</p>
          </div>

          <div className="space-y-2 border-t border-codex-border pt-3">
            <h4 className="text-xs font-semibold text-codex-muted uppercase tracking-wide">审批策略</h4>
            <Select
              value={approvalMode}
              onChange={(e) => setApprovalMode(e.target.value as ApprovalConfig['mode'])}
              className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
            >
              {APPROVAL_OPTIONS.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </Select>
            {approvalMode === 'auto_expire_time' && (
              <div className="space-y-1">
                <label className="text-xs text-codex-muted">过期秒数</label>
                <input
                  type="number"
                  value={expireSec}
                  onChange={(e) => setExpireSec(parseInt(e.target.value) || 0)}
                  className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
                />
              </div>
            )}
            {approvalMode === 'auto_by_rules' && (
              <div className="space-y-1">
                <label className="text-xs text-codex-muted">白名单（逗号或换行分隔）</label>
                <textarea
                  value={whitelist}
                  onChange={(e) => setWhitelist(e.target.value)}
                  placeholder={`例如:\nfile_read\nnote_read\npaper_search`}
                  rows={3}
                  className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light resize-none"
                />
              </div>
            )}
          </div>

          <div className="grid grid-cols-2 sm:grid-cols-4 gap-3 border-t border-codex-border pt-3">
            <div className="space-y-1">
              <label className="text-xs text-codex-muted">最大推理轮次</label>
              <input
                type="number"
                value={maxLoops}
                onChange={(e) => setMaxLoops(parseInt(e.target.value) || 0)}
                className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
              />
            </div>
            <div className="space-y-1">
              <label className="text-xs text-codex-muted">单轮词元输出上限</label>
              <input
                type="number"
                value={maxTokens}
                placeholder="跟随模型"
                onChange={(e) => setMaxTokens(e.target.value)}
                className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
              />
            </div>
            <div className="space-y-1">
              <label className="text-xs text-codex-muted">上下文限制</label>
              <input
                type="number"
                value={contextBudget}
                onChange={(e) => setContextBudget(parseInt(e.target.value) || 0)}
                className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
              />
            </div>
            <div className="space-y-1">
              <label className="text-xs text-codex-muted">最大记忆轮数</label>
              <input
                type="number"
                value={maxMemoryRounds}
                onChange={(e) => setMaxMemoryRounds(parseInt(e.target.value) || 0)}
                className="w-full bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
              />
            </div>
          </div>

          <div className="space-y-3 border-t border-codex-border pt-3">
            <h4 className="text-xs font-semibold text-codex-muted uppercase tracking-wide">技能挂载</h4>
            {availableSkills.length === 0 ? (
              <p className="text-[11px] text-codex-muted leading-relaxed">
                还没有安装技能。在对话页左侧「插件」中通过文件夹或压缩包导入后，即可在此挂载到本会话。
              </p>
            ) : (
              <div className="space-y-1">
                {availableSkills.map((s) => (
                  <label
                    key={s.name}
                    className="flex items-start gap-2 px-2 py-1.5 rounded-md hover:bg-codex-hover cursor-pointer"
                  >
                    <input
                      type="checkbox"
                      checked={selectedSkills.includes(s.name)}
                      onChange={(e) =>
                        setSelectedSkills(
                          e.target.checked
                            ? [...selectedSkills, s.name]
                            : selectedSkills.filter((n) => n !== s.name)
                        )
                      }
                      className="mt-0.5 accent-codex-accent"
                    />
                    <span className="min-w-0">
                      <span className="block text-[13px] text-codex-primary font-mono">{s.name}</span>
                      {s.description && (
                        <span className="block text-[11px] text-codex-muted truncate">{s.description}</span>
                      )}
                    </span>
                  </label>
                ))}
              </div>
            )}
          </div>

          <div className="space-y-3 border-t border-codex-border pt-3">
            <h4 className="text-xs font-semibold text-codex-muted uppercase tracking-wide">存储路径</h4>
            <DirField
              label="记忆目录"
              value={memoryDir || defaultMemoryDir}
              onChange={setMemoryDir}
              placeholder="留空使用智能体默认值"
            />
            <DirField
              label="技能目录"
              value={skillsDir || defaultSkillsDir}
              onChange={setSkillsDir}
              placeholder="留空使用智能体默认值"
            />
          </div>
        </div>

        <div className="flex justify-end gap-3 px-6 py-4 border-t border-codex-border">
          <button
            onClick={onClose}
            className="px-4 py-2 rounded-lg border border-codex-border text-sm text-codex-secondary hover:bg-codex-hover"
          >
            取消
          </button>
          <button
            onClick={handleSave}
            disabled={saving || !name.trim()}
            className="px-4 py-2 rounded-lg bg-codex-accent text-black text-sm font-semibold hover:bg-codex-accent-hover disabled:opacity-50"
          >
            {saving ? '保存中...' : '保存'}
          </button>
        </div>
      </div>
    </Modal>
  );
}

/** The directory fields show the device-level effective path when the
 *  session has no override. Saving that same path back must stay "no
 *  override" (undefined) so the session keeps following the device setting;
 *  only a genuinely different path is stored. */
function dirOverrideForSave(value: string, effectiveDefault: string): string | undefined {
  const v = value.trim();
  if (!v) return undefined;
  const norm = (p: string) => p.trim().replace(/[\\/]+$/, '');
  if (effectiveDefault && norm(v) === norm(effectiveDefault)) return undefined;
  return v;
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
      <label className="text-xs text-codex-muted">{label}</label>
      <div className="flex items-center gap-2">
        <input
          type="text"
          value={value}
          placeholder={placeholder}
          onChange={(e) => onChange(e.target.value)}
          className="flex-1 bg-codex-bg border border-codex-border rounded-lg px-3 py-2 text-sm text-codex-primary outline-none focus:border-codex-border-light"
        />
        <button
          onClick={handlePick}
          className="flex items-center gap-1 px-2.5 py-2 rounded-lg border border-codex-border text-codex-secondary hover:bg-codex-hover"
          title="选择文件夹"
        >
          <FolderOpen size={14} />
        </button>
      </div>
    </div>
  );
}
