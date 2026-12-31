import { Minus, Square, Copy, X, FileText, Search, Bookmark, Star, Menu, CircleHelp } from 'lucide-react';
import { useState, useEffect, useCallback, useRef } from 'react';
import { navIcon, tabIconNode } from '@/lib/tabIcons';
import { createPortal } from 'react-dom';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { useRouterState, useNavigate } from '@tanstack/react-router';
import { useShellStore } from '@/stores/shellStore';
import { useTabStore, HOME_TAB_ID, type Tab } from '@/stores/tabStore';
import { notesCreate, bookmarksCreate } from '@/lib/tauri';
import { openNoteTab } from '@/lib/openNote';
import { GlobalAiTasks } from './GlobalAiTasks';
import { GlobalE2eeRestoreTask } from './GlobalE2eeRestoreTask';
import { ContextMenu } from '@/components/ui/ContextMenu';
import { Modal } from '@/components/ui/Modal';
import { useTaskCenterStore, ensureTaskCenterListeners } from '@/stores/taskCenterStore';
import { paperLayoutCancel } from '@/lib/tauri';

function isTauri(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

function SidebarToggleIcon({ collapsed }: { collapsed: boolean }) {
  return (
    <div className="relative w-4 h-4 border border-current rounded-[3px]">
      <div
        className={`absolute left-[3px] top-[3px] bottom-[3px] rounded-[2px] bg-current transition-all duration-200 ${
          collapsed ? 'w-[1px]' : 'w-[3px]'
        }`}
      />
    </div>
  );
}

const PRIMARY_NAV = [
  { path: '/library', title: '图书馆', shortcut: 'Ctrl+1', icon: 'library' },
  // Keep 笔记 before 对话 to preserve the existing title-bar order:
  // the new chat shortcut lands between 笔记 and 搜索.
  { path: '/notes', title: '笔记', shortcut: 'Ctrl+3', icon: 'note' },
  { path: '/chat', title: '对话', shortcut: 'Ctrl+2', icon: 'chat' },
] as const;

interface MenuItem {
  label?: string;
  shortcut?: string;
  action?: () => void;
  disabled?: boolean;
  separator?: boolean;
}

let currentZoom = 1;
const applyZoom = async (delta: number) => {
  currentZoom = delta === 0 ? 1 : Math.max(0.5, Math.min(2, currentZoom + delta));
  if (typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window) {
    const { getCurrentWebview } = await import('@tauri-apps/api/webview');
    await getCurrentWebview().setZoom(currentZoom);
  }
};

export function TitleBar() {
  const [inTauri, setInTauri] = useState(false);
  const [openMenu, setOpenMenu] = useState<string | null>(null);
  const [tabContextMenu, setTabContextMenu] = useState<{ x: number; y: number; tabId: string } | null>(null);
  const [helpOpen, setHelpOpen] = useState(false);
  const [pendingClose, setPendingClose] = useState<{ papers: string[]; run: () => void } | null>(null);
  const [appVersion, setAppVersion] = useState('0.1.0');
  const menuBarRef = useRef<HTMLDivElement>(null);
  const helpBtnRef = useRef<HTMLButtonElement>(null);
  const helpPanelRef = useRef<HTMLDivElement>(null);

  const { sidePanelCollapsed, toggleSidePanel, isMaximized, setIsMaximized } = useShellStore();
  const { location } = useRouterState();
  const isReader = location.pathname.startsWith('/reader/');

  const { tabs, activeTabId, activate, close, closeAll, closeOthers, closeToRight, closeToLeft, openRoute } = useTabStore();
  const navigate = useNavigate();
  const homeTab = tabs.find((t) => t.id === HOME_TAB_ID);
  const homeRoute = homeTab?.route;
  const primaryNav = PRIMARY_NAV.filter((item) => item.path !== homeRoute);

  useEffect(() => {
    ensureTaskCenterListeners();
    setInTauri(isTauri());
    if (!isTauri()) return;
    let unlisten: (() => void) | undefined;
    const win = getCurrentWindow();
    win.isMaximized().then(setIsMaximized).catch(() => {});
    win.onResized(async () => { const m = await win.isMaximized(); setIsMaximized(m); }).then((fn) => { unlisten = fn; });
    return () => { unlisten?.(); };
  }, [setIsMaximized]);

  useEffect(() => {
    if (!openMenu) return;
    const handler = (e: MouseEvent) => {
      if (menuBarRef.current && !menuBarRef.current.contains(e.target as Node)) {
        setOpenMenu(null);
      }
    };
    document.addEventListener('mousedown', handler);
    return () => document.removeEventListener('mousedown', handler);
  }, [openMenu]);

  useEffect(() => {
    if (!openMenu) return;
    const handler = (e: KeyboardEvent) => { if (e.key === 'Escape') setOpenMenu(null); };
    document.addEventListener('keydown', handler);
    return () => document.removeEventListener('keydown', handler);
  }, [openMenu]);

  // Fetch the app version (Tauri) with a package fallback.
  useEffect(() => {
    if (!isTauri()) return;
    import('@tauri-apps/api/app')
      .then(({ getVersion }) => getVersion())
      .then((v) => setAppVersion(v))
      .catch(() => { /* keep fallback */ });
  }, []);

  // Close the help panel on click-away / Escape.
  useEffect(() => {
    if (!helpOpen) return;
    const onMouseDown = (e: MouseEvent) => {
      const btn = helpBtnRef.current;
      const panel = helpPanelRef.current;
      if (btn && btn.contains(e.target as Node)) return;
      if (panel && panel.contains(e.target as Node)) return;
      setHelpOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setHelpOpen(false);
    };
    document.addEventListener('mousedown', onMouseDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('mousedown', onMouseDown);
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [helpOpen]);

  const handleMinimize = useCallback(() => getCurrentWindow().minimize().catch(() => {}), []);
  const handleToggleMaximize = useCallback(() => getCurrentWindow().toggleMaximize().catch(() => {}), []);
  const handleClose = useCallback(() => getCurrentWindow().close().catch(() => {}), []);

  const openRouteTab = useCallback((route: string, title: string, icon?: string) => {
    const tab = openRoute(route, { title, icon });
    if (tab.params) {
      navigate({ to: tab.route, params: tab.params });
    } else {
      navigate({ to: tab.route });
    }
  }, [navigate, openRoute]);

  const creatingNoteRef = useRef(false);
  const handleNewNote = useCallback(async () => {
    if (creatingNoteRef.current) return;
    creatingNoteRef.current = true;
    try {
      const note = await notesCreate('新笔记', '', undefined, undefined, false);
      openNoteTab(navigate, note);
      window.dispatchEvent(new CustomEvent('siku:note-created', { detail: note.id }));
    } catch (err) {
      console.error('新建笔记失败:', err);
    } finally {
      setTimeout(() => { creatingNoteRef.current = false; }, 300);
    }
  }, [navigate]);

  const tabRefs = useRef<Map<string, HTMLDivElement>>(new Map());
  const tabStripRef = useRef<HTMLDivElement | null>(null);
  const stripDragRef = useRef<{ x: number; left: number } | null>(null);

  const handleActivateTab = useCallback((tabId: string) => {
    const tab = useTabStore.getState().findById(tabId);
    if (!tab) return;
    activate(tabId);
    navigate({ to: tab.route, params: tab.params, search: tab.search });
  }, [activate, navigate]);

  // A tab that is activated from elsewhere (menu, Ctrl+Tab, a link) must not
  // stay scrolled out of sight.
  useEffect(() => {
    if (!activeTabId || activeTabId === HOME_TAB_ID) return;
    tabRefs.current.get(activeTabId)?.scrollIntoView({ inline: 'nearest', block: 'nearest' });
  }, [activeTabId]);

  const closeTabNow = useCallback((tabId: string) => {
    close(tabId);
    const { activeTabId: nextId, tabs: remaining } = useTabStore.getState();
    if (nextId) {
      const next = remaining.find((t) => t.id === nextId);
      if (next) navigate({ to: next.route, params: next.params, search: next.search });
      else navigate({ to: '/library' });
    } else {
      navigate({ to: '/library' });
    }
  }, [close, navigate]);

  const requestCloseTabs = useCallback((tabIds: string[], run: () => void) => {
    const papers = [...new Set(tabIds.map((tabId) => useTabStore.getState().findById(tabId)?.params?.paperId).filter((v): v is string => !!v))];
    const running = papers.filter((paperId) => useTaskCenterStore.getState().items[`layout:${paperId}`]?.status === 'running');
    if (running.length > 0) {
      setPendingClose({ papers: running, run });
      return;
    }
    run();
  }, []);

  const requestCloseTab = useCallback((tabId: string) => {
    requestCloseTabs([tabId], () => closeTabNow(tabId));
  }, [closeTabNow, requestCloseTabs]);

  const handleCloseTab = useCallback((e: React.MouseEvent, tabId: string) => {
    e.stopPropagation();
    requestCloseTab(tabId);
  }, [requestCloseTab]);

  const handleTabContextMenu = useCallback((e: React.MouseEvent, tabId: string) => {
    e.preventDefault();
    setTabContextMenu({ x: e.clientX, y: e.clientY, tabId });
  }, []);

  const finishContextClose = useCallback((targetTabId: string, action: () => void) => {
    action();
    setTabContextMenu(null);
    const { activeTabId: nextId, tabs: remaining } = useTabStore.getState();
    if (nextId && nextId !== targetTabId) {
      const next = remaining.find((t) => t.id === nextId);
      if (next) navigate({ to: next.route, params: next.params, search: next.search });
    }
  }, [navigate]);

  // Keep the active tab indicator in sync with the actual route. Some
  // navigations (browser back/forward, in-page links, keyboard shortcuts)
  // change the URL without updating activeTabId, causing the wrong tab to be
  // highlighted.
  useEffect(() => {
    const pathname = location.pathname;
    const noteSearch = (location.search as { note?: unknown }).note;
    const matched = tabs.find((t) => {
      // Note tabs are keyed by their ?note=<id> search param: match exactly so
      // the "笔记" list-home tab (no search) and individual note tabs highlight
      // independently.
      if (t.route === '/notes') {
        if (pathname !== '/notes') return false;
        const tabNote = typeof t.search?.note === 'string' ? t.search.note : undefined;
        const locNote = typeof noteSearch === 'string' ? noteSearch : undefined;
        return tabNote === locNote;
      }
      if (t.route === '/reader/$paperId') {
        return pathname.startsWith('/reader/') && t.params?.paperId === pathname.split('/')[2];
      }
      return pathname.startsWith(t.route);
    });
    if (matched && matched.id !== activeTabId) {
      activate(matched.id);
    }
  }, [location.pathname, location.search, tabs, activeTabId, activate]);

  const dispatch = (name: string, detail?: string) => {
    window.dispatchEvent(new CustomEvent(name, detail ? { detail } : undefined));
  };

  const appMenu: MenuItem[] = [
    { label: '导入 PDF...', shortcut: 'Ctrl+I', action: () => dispatch('siku:import-pdf') },
    { label: '从文件夹导入...', action: () => dispatch('siku:import-folder') },
    { label: '从 Zotero 导入...', action: () => dispatch('siku:import-zotero') },
    { label: '从链接导入...', action: () => dispatch('siku:import-from-link') },
    { label: '新建笔记', shortcut: 'Ctrl+N', action: handleNewNote },
    { separator: true },
    { label: '设置', shortcut: 'Ctrl+,', action: () => openRouteTab('/settings', '设置', 'settings') },
  ];

  const editMenu: MenuItem[] = [
    { label: '撤销', shortcut: 'Ctrl+Z', action: () => document.execCommand('undo') },
    { label: '重做', shortcut: 'Ctrl+Y', action: () => document.execCommand('redo') },
    { separator: true },
    { label: '剪切', shortcut: 'Ctrl+X', action: () => document.execCommand('cut') },
    { label: '复制', shortcut: 'Ctrl+C', action: () => document.execCommand('copy') },
    { label: '粘贴', shortcut: 'Ctrl+V', action: () => document.execCommand('paste') },
  ];

  const viewMenu: MenuItem[] = [
    { label: '放大', shortcut: 'Ctrl+=', action: () => applyZoom(0.1) },
    { label: '缩小', shortcut: 'Ctrl+-', action: () => applyZoom(-0.1) },
    { label: '重置缩放', shortcut: 'Ctrl+0', action: () => applyZoom(0) },
    { separator: true },
    { label: '切换翻译面板', shortcut: 'Ctrl+T', action: () => dispatch('siku:toggle-translation') },
  ];

  const goMenu: MenuItem[] = [
    { label: '图书馆', shortcut: 'Ctrl+1', action: () => openRouteTab('/library', '图书馆', 'home') },
    { label: '对话', shortcut: 'Ctrl+2', action: () => openRouteTab('/chat', '对话', 'chat') },
    { label: '笔记', shortcut: 'Ctrl+3', action: () => openRouteTab('/notes', '笔记', 'note') },
    { label: '知识库', shortcut: 'Ctrl+4', action: () => openRouteTab('/knowledge', '知识库', 'knowledge') },
    { label: '文件', shortcut: 'Ctrl+5', action: () => openRouteTab('/files', '文件', 'files') },
  ];

  const toolsMenu: MenuItem[] = [
    { label: '研究追踪', shortcut: 'Ctrl+R', action: () => openRouteTab('/research', '研究追踪', 'research') },
    { separator: true },
    { label: '关系图谱', action: () => openRouteTab('/graph', '关系图谱', 'graph') },
  ];

  const quitItem: MenuItem = { label: '退出', shortcut: 'Alt+F4', action: handleClose };

  const menuGroups: { label: string; items: MenuItem[] }[] = [
    { label: '文件', items: appMenu },
    { label: '编辑', items: editMenu },
    { label: '查看', items: viewMenu },
    { label: '前往', items: goMenu },
    { label: '工具', items: toolsMenu },
    { label: '', items: [{ separator: true }, quitItem] },
  ];

  const renderTab = (tab: Tab) => {
    const active = tab.id === activeTabId;
    return (
      <div
        key={tab.id}
        data-no-drag
        data-tauri-drag-region="false"
        onClick={() => handleActivateTab(tab.id)}
        onContextMenu={(e) => handleTabContextMenu(e, tab.id)}
        ref={(el) => {
          if (el) tabRefs.current.set(tab.id, el);
          else tabRefs.current.delete(tab.id);
        }}
        className={`flex items-center gap-1.5 px-2.5 h-[28px] text-xs cursor-pointer border-r border-surface-hover transition-colors shrink-0 min-w-[104px] max-w-[190px] group select-none ${
          active
            ? 'bg-background text-text-primary border-t-2 border-t-primary'
            : 'text-text-secondary hover:bg-surface-hover hover:text-text-primary'
        }`}
        title={tab.title}
      >
        {tabIconNode(tab)}
        <span className="truncate flex-1">{tab.title}</span>
        {tab.closable !== false && (
          <button
            onClick={(e) => handleCloseTab(e, tab.id)}
            className="shrink-0 p-0.5 rounded hover:bg-surface-hover text-text-secondary/40 hover:text-red-400 opacity-0 group-hover:opacity-100 transition-opacity"
          >
            <X size={11} />
          </button>
        )}
      </div>
    );
  };

  return (
    <div
      data-tauri-drag-region="deep"
      className="titlebar-drag flex items-center h-[38px] bg-surface border-b border-surface-hover select-none shrink-0"
      onDoubleClick={inTauri ? handleToggleMaximize : undefined}
    >
      {/* Left: sidebar toggle + menu + view toggles */}
      <div className="flex items-center h-full gap-0.5 pl-1.5" ref={menuBarRef}>
        {!isReader && (
          <button
            onClick={toggleSidePanel}
            className="h-[28px] w-[28px] flex items-center justify-center rounded text-text-secondary hover:text-text-primary hover:bg-surface-hover transition-colors"
            title={sidePanelCollapsed ? '展开侧边栏' : '折叠侧边栏'}
          >
            <SidebarToggleIcon collapsed={sidePanelCollapsed} />
          </button>
        )}

        <div className="relative">
          <button
            onClick={() => setOpenMenu(openMenu === 'app' ? null : 'app')}
            className={`h-[28px] w-[28px] flex items-center justify-center rounded text-text-secondary hover:text-text-primary hover:bg-surface-hover transition-colors ${openMenu === 'app' ? 'bg-surface-hover text-text-primary' : ''}`}
            title="菜单"
          >
            <Menu size={15} />
          </button>
          {openMenu === 'app' && (
            <div data-no-drag data-tauri-drag-region="false" className="absolute top-full left-0 mt-0.5 bg-surface border border-surface-hover rounded-lg shadow-xl z-50 py-1 min-w-[200px] max-h-[70vh] overflow-y-auto">
              {menuGroups.map((group, groupIdx) => (
                <div key={group.label || `group-${groupIdx}`}>
                  {group.label && (
                    <div className="px-3 py-1 text-[10px] text-text-secondary/60 uppercase tracking-wider">{group.label}</div>
                  )}
                  {group.items.map((item, i) =>
                    item.separator ? (
                      <div key={i} className="my-1 border-t border-surface-hover" />
                    ) : (
                      <button
                        key={i}
                        disabled={item.disabled}
                        onClick={() => { item.action?.(); setOpenMenu(null); }}
                        className="w-full flex items-center justify-between px-3 py-1.5 text-xs text-text-primary hover:bg-primary/20 hover:text-primary disabled:opacity-30 disabled:cursor-default transition-colors"
                      >
                        <span>{item.label}</span>
                        {item.shortcut && <span className="text-text-secondary/50 ml-4 text-[10px]">{item.shortcut}</span>}
                      </button>
                    )
                  )}
                </div>
              ))}
            </div>
          )}
        </div>

        {primaryNav.map((item) => {
          const active = location.pathname === item.path || location.pathname.startsWith(`${item.path}/`);
          return (
            <button
              key={item.path}
              onClick={() => openRouteTab(item.path, item.title, item.icon)}
              className={`h-[28px] w-[28px] flex items-center justify-center rounded text-text-secondary hover:text-text-primary hover:bg-surface-hover transition-colors ${active ? 'text-primary' : ''}`}
              title={`${item.title} (${item.shortcut})`}
            >
              {item.path === '/notes' ? <FileText size={15} /> : navIcon(item.path, 15)}
            </button>
          );
        })}
        <button
          onClick={() => dispatch('siku:global-search')}
          className="h-[28px] w-[28px] flex items-center justify-center rounded text-text-secondary hover:text-text-primary hover:bg-surface-hover transition-colors"
          title="搜索"
        >
          <Search size={15} />
        </button>
        <button
          onClick={async () => {
            const tab = tabs.find((t) => t.id === activeTabId);
            const title = tab?.title || document.title || location.pathname;
            try {
              await bookmarksCreate({ title, route: location.pathname, params_json: JSON.stringify(location.search) });
            } catch (err) {
              console.error('添加书签失败:', err);
            }
          }}
          className="h-[28px] w-[28px] flex items-center justify-center rounded text-text-secondary hover:text-text-primary hover:bg-surface-hover transition-colors"
          title="收藏当前页 (Ctrl+D)"
        >
          <Star size={15} />
        </button>
        <button
          onClick={() => openRouteTab('/bookmarks', '书签', 'bookmark')}
          className={`h-[28px] w-[28px] flex items-center justify-center rounded text-text-secondary hover:text-text-primary hover:bg-surface-hover transition-colors ${location.pathname === '/bookmarks' ? 'text-primary' : ''}`}
          title="书签"
        >
          <Bookmark size={15} />
        </button>
      </div>

      {/* Center: tabs */}
      <div className="flex-1 flex items-center h-full overflow-hidden">
        <button
          ref={helpBtnRef}
          onClick={() => setHelpOpen((v) => !v)}
          className={`h-6 w-6 mx-1 flex items-center justify-center rounded transition-colors shrink-0 ${
            helpOpen ? 'bg-surface-hover text-primary' : 'text-text-secondary hover:text-text-primary hover:bg-surface-hover'
          }`}
          title="应用信息与快捷键"
        >
          <CircleHelp size={15} />
        </button>
        {helpOpen &&
          helpBtnRef.current &&
          createPortal(
            (() => {
              const rect = helpBtnRef.current!.getBoundingClientRect();
              const left = Math.min(rect.left, window.innerWidth - 300 - 8);
              const top = rect.bottom + 6;
              return (
                <div
                  ref={helpPanelRef}
                  data-no-drag
                  className="fixed z-[5000] w-[300px] overflow-y-auto bg-surface border border-surface-hover rounded-lg shadow-2xl"
                  // Height budget = whatever is left below the anchor, capped at
                  // 70vh: on a short window the panel used to run past the
                  // bottom edge (its lower actions were unreachable).
                  style={{ left, top, maxHeight: `min(70vh, calc(100dvh - ${top + 8}px))` }}
                >
                  {/* Version */}
                  <div className="px-4 py-3 border-b border-surface-hover">
                    <div className="text-sm font-semibold text-text-primary">思库</div>
                    <div className="text-xs text-text-secondary/60 mt-0.5">版本 {appVersion}</div>
                  </div>

                  {/* Common actions */}
                  <div className="px-1.5 py-2 border-b border-surface-hover">
                    <div className="px-2.5 py-1 text-[10px] text-text-secondary/60 uppercase tracking-wider">常用操作</div>
                    {[
                      { label: '全局搜索', shortcut: 'Ctrl+K', action: () => dispatch('siku:global-search') },
                      { label: '新建笔记', shortcut: 'Ctrl+N', action: handleNewNote },
                      { label: '导入 PDF', shortcut: 'Ctrl+I', action: () => dispatch('siku:import-pdf') },
                      { label: '打开设置', shortcut: 'Ctrl+,', action: () => openRouteTab('/settings', '设置', 'settings') },
                    ].map((cmd) => (
                      <button
                        key={cmd.label}
                        onClick={() => { cmd.action(); setHelpOpen(false); }}
                        className="w-full flex items-center justify-between px-2.5 py-1.5 rounded text-xs text-text-primary hover:bg-primary/20 hover:text-primary transition-colors"
                      >
                        <span>{cmd.label}</span>
                        <span className="text-text-secondary/50 text-[10px]">{cmd.shortcut}</span>
                      </button>
                    ))}
                  </div>

                  {/* Shortcut reference */}
                  <div className="px-1.5 py-2">
                    <div className="px-2.5 py-1 text-[10px] text-text-secondary/60 uppercase tracking-wider">快捷键</div>
                    {[
                      ['图书馆', 'Ctrl+1'], ['对话', 'Ctrl+2'], ['笔记', 'Ctrl+3'],
                      ['知识库', 'Ctrl+4'], ['文件', 'Ctrl+5'], ['科研追踪', 'Ctrl+R'],
                      ['收藏当前页', 'Ctrl+D'], ['切换宠物', 'Ctrl+Shift+P'],
                      ['新建智能体', 'Ctrl+Shift+N'], ['新建笔记', 'Ctrl+N'],
                      ['导入 PDF', 'Ctrl+I'], ['全局搜索', 'Ctrl+K'],
                      ['全局截图（最小化也可用）', 'Ctrl+Shift+S'],
                      ['放大 / 缩小', 'Ctrl+= / Ctrl+-'], ['重置缩放', 'Ctrl+0'],
                      ['翻译面板', 'Ctrl+T'], ['退出', 'Alt+F4'],
                    ].map(([label, shortcut]) => (
                      <div key={label} className="flex items-center justify-between px-2.5 py-1 rounded text-xs text-text-secondary">
                        <span>{label}</span>
                        <span className="text-text-secondary/40 text-[10px]">{shortcut}</span>
                      </div>
                    ))}
                  </div>
                </div>
              );
            })(),
            document.body
          )}
        {/* Home tab is pinned outside the scroll strip so it is always
            one click away; the other tabs scroll independently. */}
        {homeTab && (
          <div className="flex items-center h-full shrink-0">{renderTab(homeTab)}</div>
        )}

        {/* Tab strip: tabs keep a minimum width and the strip scrolls instead of
            squeezing them — compressing titles until they read "笔" hides the
            only thing that identifies a tab. It has no scrollbar, so the strip is
            driven by the wheel and by dragging its background; when there is
            nothing to scroll the press is left to the window-drag region. */}
        <div
          ref={tabStripRef}
          className="flex-1 min-w-0 flex items-center h-full overflow-x-auto overflow-y-hidden tabstrip"
          onWheel={(e) => {
            if (e.deltaY === 0) return;
            e.currentTarget.scrollLeft += e.deltaY;
          }}
          onPointerDown={(e) => {
            const el = e.currentTarget;
            if (el.scrollWidth <= el.clientWidth) return;
            if ((e.target as HTMLElement).closest('[data-no-drag]')) return;
            stripDragRef.current = { x: e.clientX, left: el.scrollLeft };
            el.setPointerCapture(e.pointerId);
          }}
          onPointerMove={(e) => {
            const drag = stripDragRef.current;
            if (!drag) return;
            e.currentTarget.scrollLeft = drag.left - (e.clientX - drag.x);
          }}
          onPointerUp={(e) => {
            stripDragRef.current = null;
            if (e.currentTarget.hasPointerCapture(e.pointerId)) {
              e.currentTarget.releasePointerCapture(e.pointerId);
            }
          }}
          onPointerCancel={() => {
            stripDragRef.current = null;
          }}
        >
          {tabs.filter((tab) => tab.id !== HOME_TAB_ID).map(renderTab)}
        </div>
      </div>

      {/* Tab context menu — shared ContextMenu (portal + viewport clamp) so a
          tab near the right/bottom edge cannot clip the menu. */}
      {tabContextMenu && (
        <ContextMenu
          x={tabContextMenu.x}
          y={tabContextMenu.y}
          onClose={() => setTabContextMenu(null)}
          items={[
            { label: '关闭', onClick: () => { setTabContextMenu(null); requestCloseTab(tabContextMenu.tabId); } },
            { label: '关闭其他', separatorBefore: true, onClick: () => { const keep = tabContextMenu.tabId; const ids = useTabStore.getState().tabs.filter((t) => t.id !== keep && t.closable !== false).map((t) => t.id); requestCloseTabs(ids, () => finishContextClose(keep, () => closeOthers(keep))); setTabContextMenu(null); } },
            { label: '关闭右侧', separatorBefore: true, onClick: () => { const id = tabContextMenu.tabId; const list = useTabStore.getState().tabs; const idx = list.findIndex((t) => t.id === id); const ids = list.slice(idx + 1).filter((t) => t.closable !== false).map((t) => t.id); requestCloseTabs(ids, () => finishContextClose(id, () => closeToRight(id))); setTabContextMenu(null); } },
            { label: '关闭左侧', separatorBefore: true, onClick: () => { const id = tabContextMenu.tabId; const list = useTabStore.getState().tabs; const idx = list.findIndex((t) => t.id === id); const ids = list.slice(0, idx).filter((t) => t.closable !== false).map((t) => t.id); requestCloseTabs(ids, () => finishContextClose(id, () => closeToLeft(id))); setTabContextMenu(null); } },
            { label: '全部关闭', separatorBefore: true, onClick: () => { const ids = useTabStore.getState().tabs.filter((t) => t.closable !== false).map((t) => t.id); requestCloseTabs(ids, () => finishContextClose(activeTabId ?? '', () => closeAll())); setTabContextMenu(null); } },
          ]}
        />
      )}

      {/* Global restore task: visible even after navigating away from E2EE settings. */}
      <GlobalE2eeRestoreTask />

      {/* Global AI task chips (综述 / 表格列 / 分类) — before window controls */}
      <GlobalAiTasks />

      {/* Right: window controls (Tauri only) */}
      {inTauri && (
        <div className="flex items-center h-full shrink-0">
          <button onClick={handleMinimize} className="h-full w-11 flex items-center justify-center text-text-secondary hover:text-text-primary hover:bg-surface-hover transition-colors">
            <Minus size={16} strokeWidth={1.5} />
          </button>
          <button onClick={handleToggleMaximize} className="h-full w-11 flex items-center justify-center text-text-secondary hover:text-text-primary hover:bg-surface-hover transition-colors">
            {isMaximized ? <Copy size={14} strokeWidth={1.5} /> : <Square size={14} strokeWidth={1.5} />}
          </button>
          <button onClick={handleClose} className="h-full w-11 flex items-center justify-center text-text-secondary hover:text-white hover:bg-red-500/80 transition-colors">
            <X size={18} strokeWidth={1.5} />
          </button>
        </div>
      )}
      {pendingClose && (
        <Modal onClose={() => setPendingClose(null)} zTier="workspaceModal">
          <div className="w-full max-w-sm rounded-lg border border-surface-hover bg-background p-4 shadow-2xl">
            <div className="mb-2 text-sm font-medium text-text-primary">AI 版式仍在后台生成</div>
            <p className="mb-4 text-xs leading-relaxed text-text-secondary/70">
              关闭标签页不会停止生成。任务会继续显示在任务中心，完成后可以重新打开文献查看。
            </p>
            <div className="flex justify-end gap-2">
              <button onClick={() => setPendingClose(null)} className="rounded border border-surface-hover px-3 py-1.5 text-xs text-text-secondary hover:bg-surface-hover">取消</button>
              <button
                onClick={() => { const papers = pendingClose.papers; setPendingClose(null); void Promise.all(papers.map((id) => paperLayoutCancel(id).catch(() => {}))); pendingClose.run(); }}
                className="rounded border border-red-500/30 bg-red-500/10 px-3 py-1.5 text-xs text-red-400 hover:bg-red-500/20"
              >
                停止并关闭
              </button>
              <button
                onClick={() => { const run = pendingClose.run; setPendingClose(null); run(); }}
                className="rounded bg-primary px-3 py-1.5 text-xs text-primary-foreground hover:bg-primary-hover"
              >
                继续后台生成
              </button>
            </div>
          </div>
        </Modal>
      )}

    </div>
  );
}
