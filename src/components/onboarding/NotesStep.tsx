import { useState } from 'react';
import { Check, Loader2, StickyNote } from 'lucide-react';
import { notesCreate, vaultCreate, vaultImport, vaultList, vaultSetCurrent } from '@/lib/tauri';
import { pickDirectory } from '@/lib/pickDirectory';

/** Welcome note doubles as a beginner's guide — a narrative tour, not a
 *  feature dump: it walks the read → excerpt → AI-summarize → note loop that
 *  makes the app more than a Zotero + Obsidian + chatbot bundle. */
const WELCOME_NOTE = `# 欢迎使用思库

这是一篇可以随便改、随时删的欢迎笔记。花几分钟读完，你会知道思库怎么把「读文献、做笔记、用 AI」串起来。

## 思库是什么

思库把文献管理、笔记和 AI 聊天放进同一个本地知识库：

- 图书馆：管文献，导入本地 PDF 或 Zotero
- 笔记：承接阅读、摘录和 AI 产出
- AI 智能体：读文献、写笔记、整理知识库，也能调用文件、浏览器、脚本和定时任务

更多功能等待你的探索。

## 一条典型工作流

导入文献 → 阅读与划线 → 摘录到智思 → 让 AI 总结 → 写进笔记。

需要更完整的阅读体验时，再进入 **AI 版式**，把 PDF 重建为带标题、段落、图表和公式的 Markdown。

## AI 版式：PDF 变成可读的 Markdown

入口：

**对照 → Markdown → 开始生成 AI 版式**

生成范围：

- 全部页面：完整归档
- 正文优先：尝试跳过参考文献和附录
- 当前页：先试一页
- 自定义起止页：只处理需要的部分

生成中可以关闭标签页，任务会继续在**任务中心**运行。部分完成时，下次可以继续生成，不必从头开始。

## 对照阅读与沉浸阅读

**对照**适合核对：

- 左边 PDF，右边 Markdown
- 点击 Markdown block 会高亮 PDF 对应区域
- 适合检查识别是否准确

**沉浸阅读**适合日常阅读：

- 隐藏 PDF，Markdown 单栏显示
- 可以打开目录
- 阅读宽度支持标准、宽、全宽
- 支持原文、双语、译文
- 按 Esc 退出

## 手动修正 Markdown 块

AI 生成结果可以持续修正。每个可见 block 悬停时都有：

**翻译  编辑  区域**

- 翻译：翻译这个 block
- 编辑：修改 Markdown 源码
- 区域：在 PDF 中重新框选这个 block

### 文本块：重新框选区域

当模型把段落框偏了、跨栏没框全，或者你想重新指定归属范围：

1. 把鼠标移到 Markdown 文本块上
2. 点击「区域」
3. PDF 上方会提示：在 PDF 中选中文字
4. 在 PDF 中选中要归属这个 block 的文字
5. 选区工具栏出现「更新区域」
6. 点击「更新区域」
7. block 的 PDF 区域和反向高亮会更新

默认只修正区域，不会自动改 Markdown 文字。跨栏文本会保留逐行的多个矩形，不会变成一个大框。

如果文字本身也错了，再点「编辑」修改源码。

### 图片、表格：重新框选截图

当图片截了半截，或者表格区域不准：

1. 把鼠标移到图片或表格 block 上
2. 点击「区域」
3. PDF 进入框选模式
4. 拖拽出完整区域
5. 松开鼠标后自动重新截图
6. Markdown 图片链接和 PDF 高亮一起更新

如果截错了，重复一次即可。图片和表格不需要单独的「重新截图」按钮，「区域」就是重新框选。

### 公式：补全 Markdown

公式显示不对时：

1. 点击「编辑」
2. 把公式定界符放在独立的两行，公式内容放在中间
3. 保存

公式块也可以点「区域」修正 PDF 位置，但公式不参与翻译。

### 图片替换

图片块点击「编辑」后，可以直接在源码编辑区粘贴新图片。思库会把图片保存为本地 asset，并自动更新 Markdown 链接。

### 手动修改保护

手动改过的 block 会被标记。重新生成单页或全部页面时，思库会先确认，避免静默覆盖你的修改。

## 笔记特色功能

### 文件夹加锁

适合存放私密笔记、未完成的草稿，或者暂时不想让 AI 读到的内容。

1. 在笔记列表里右键笔记或文件夹
2. 选择「锁定」
3. 首次使用会要求设置一个全局锁定密码
4. 锁定后内容隐藏，展开文件夹或打开笔记时需要输入密码
5. 折叠已解锁的文件夹后会重新锁定

锁定密码用于本机的访问控制。请牢记密码，忘记后无法通过普通方式恢复。

### 快速隐藏密码

在编辑器里选中一段敏感文字：

1. 右键选中的文字
2. 选择「转为密码字段」
3. 阅读视图中会显示为圆点，可以点眼睛临时查看或复制

也可以直接右键编辑器，选择「插入密码字段」。在表格单元格里右键，也有同样的「转为密码字段」。

密码字段是**显示遮盖**，方便截图、演示和共享时避免直接暴露，不是加密存储。真正需要访问控制的整篇内容，请使用笔记/文件夹锁定。

演示：!pw[这是被遮盖的内容]

### 笔记常用写法

    双链：[[另一篇笔记]]
    嵌入：![[另一篇笔记]]
    密码：!pw[API_KEY]
    图片：![说明](附件路径)

在编辑器里输入双链，可以跳到另一篇笔记；嵌入会把目标笔记内容显示在当前笔记中。

## 翻译范围

Markdown 侧的「翻译」会先让你选择范围：

- 当前页
- 正文（默认跳过参考文献、附录）
- 全部
- 按目录章节选择

图表只翻译 caption，公式不翻译。

文本侧只做页码范围：

- 当前页
- 全部
- 自定义起始页和终止页

文本侧没有章节结构，所以不做参考文献/附录自动判断。

## 任务中心

AI 版式等长任务会进入任务中心。

生成中关闭标签页时，可以选择：

- 继续后台生成
- 停止并关闭

完成或停止后，点击任务中心条目可以重新打开文献和运行详情。

## 多端同步与自建中继

AI 版式结构和 Markdown 可以跨设备同步，但图片资产不同步：

- 普通 PDF 截图：另一台机器按 bbox 从 PDF 重新裁剪
- 粘贴图片：缺失时显示「图片未同步」

多设备同步不依赖官方中继。开发者和私有部署用户可以自建：

[中继服务部署与配置](https://github.com/seekpath-ai/siku/blob/main/src-tauri/crates/sync-relay/README.md)

## 常用操作

| 操作 | 方式 |
| --- | --- |
| 新建笔记 | Ctrl+N |
| 全局截图提问 | Ctrl+Shift+S |
| 锁定笔记 / 文件夹 | 右键 → 锁定 |
| 隐藏选中文字 | 选中文字 → 右键 → 转为密码字段 |
| 插入密码字段 | 编辑器右键 → 插入密码字段 |
| 粘贴图片 | 编辑器右键 → 粘贴图片 |
| 表格增删行列 | 表格内右键 → 行 / 列 |
| 新建双链 | 输入 [[笔记标题]] |
| 退出沉浸阅读 | Esc |
| 取消区域选择 | Esc |
| 对照 / 沉浸阅读 | 顶部工具栏 |
| 任务中心 | 侧栏任务中心 |

## 遇到问题

- PDF 没有文字层：扫描版 PDF 的文本提取会受限
- AI 版式不可用：检查星标模型是否启用了视觉能力
- 中文同步异常：确认各设备开启「可选数据同步」
- 自建中继连不上：先看中继 README 的 TLS、端口和 JWT_SECRET 配置

有问题就点开宠物球问它。祝用得顺手！
`;

/** Onboarding step 4: seed the notes page — create the welcome note, or
 *  import an existing Obsidian vault (a folder of markdown files) as a new
 *  vault and switch to it. */
export function NotesStep() {
  const [noteBusy, setNoteBusy] = useState(false);
  const [noteDone, setNoteDone] = useState(false);
  const [noteError, setNoteError] = useState<string | null>(null);

  const [obsBusy, setObsBusy] = useState(false);
  const [obsResult, setObsResult] = useState<string | null>(null);
  const [obsError, setObsError] = useState<string | null>(null);

  const handleCreateWelcome = async () => {
    if (noteBusy || noteDone) return;
    setNoteBusy(true);
    setNoteError(null);
    try {
      await notesCreate('欢迎使用思库', WELCOME_NOTE);
      setNoteDone(true);
    } catch (e) {
      setNoteError(e instanceof Error ? e.message : String(e));
    } finally {
      setNoteBusy(false);
    }
  };

  const handleObsidianImport = async () => {
    if (obsBusy) return;
    const dir = await pickDirectory();
    if (!dir) return;
    setObsBusy(true);
    setObsResult(null);
    setObsError(null);
    try {
      const base = dir.split(/[\\/]/).filter(Boolean).pop() || 'Obsidian 导入';
      // Vault names are unique (the app seeds a default "cognitive-archive"
      // vault, so an identically named Obsidian folder would clash) —
      // auto-suffix instead of failing the import.
      const taken = new Set((await vaultList().catch(() => [])).map((v) => v.name));
      let name = base;
      for (let i = 2; taken.has(name); i++) {
        name = `${base} (${i})`;
      }
      const vault = await vaultCreate(name);
      const result = await vaultImport(vault.id, dir);
      await vaultSetCurrent(vault.id);
      setObsResult(`已导入 ${result.files_imported} 个文件到「${name}」并切换为当前笔记库`);
    } catch (e) {
      setObsError(e instanceof Error ? e.message : String(e));
    } finally {
      setObsBusy(false);
    }
  };

  return (
    <div className="flex flex-col gap-3 text-left">
      {/* Welcome note */}
      <div className="px-4 py-3 rounded-xl bg-background border border-surface-hover">
        <div className="flex items-center gap-2 text-sm text-text-primary mb-1">
          <StickyNote size={14} className="text-primary" />
          创建欢迎笔记
        </div>
        <p className="text-[11px] text-text-secondary mb-2.5">
          内置常用语法示例（表格、代码块、密码字段等），兼作功能说明书，可随时删除。
        </p>
        <div className="flex items-center gap-2">
          <button
            onClick={handleCreateWelcome}
            disabled={noteBusy || noteDone}
            className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-primary text-primary-foreground text-xs font-medium hover:bg-primary-hover disabled:opacity-40"
          >
            {noteBusy ? (
              <Loader2 size={12} className="animate-spin" />
            ) : noteDone ? (
              <Check size={12} />
            ) : null}
            {noteDone ? '已创建，在「笔记」页查看' : '创建欢迎笔记'}
          </button>
        </div>
        {noteError && <div className="mt-1.5 text-[11px] text-red-400 break-words">{noteError}</div>}
      </div>

      {/* Obsidian import */}
      <div className="px-4 py-3 rounded-xl bg-background border border-surface-hover">
        <div className="flex items-center gap-2 text-sm text-text-primary mb-1">
          <img src="/brand-logos/obsidian.svg" alt="Obsidian" className="w-3.5 h-3.5" />
          从 Obsidian 文件夹导入
        </div>
        <p className="text-[11px] text-text-secondary mb-2.5">
          选择一个 Obsidian 库文件夹（或任意 markdown 文件夹），导入为新的笔记库并切换过去。
        </p>
        <div className="flex items-center gap-2">
          <button
            onClick={handleObsidianImport}
            disabled={obsBusy}
            className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-surface-hover text-xs text-text-secondary hover:bg-surface-hover disabled:opacity-40"
          >
            {obsBusy && <Loader2 size={12} className="animate-spin" />}
            {obsBusy ? '导入中…' : '选择文件夹导入'}
          </button>
          {obsResult && <span className="text-[11px] text-text-secondary">{obsResult}</span>}
        </div>
        {obsError && <div className="mt-1.5 text-[11px] text-red-400 break-words">{obsError}</div>}
      </div>
    </div>
  );
}
