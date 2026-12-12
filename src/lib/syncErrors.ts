/** Error classification for account / sync failures.
 *
 *  The account commands return a structured `ApiError`
 *  ({ kind, message, status?, detail? }) so the UI can pick actionable copy
 *  without parsing reqwest strings. Legacy call sites still throw plain
 *  strings (login flow, sync engine `last_error`) — those are classified here
 *  too so both paths get the same wording. Technical details (URL, relay
 *  response body) only ever appear in the expandable "详情" section.
 */

export type ApiErrorKind =
  | 'timeout'
  | 'unreachable'
  | 'auth'
  | 'forbidden'
  | 'not_found'
  | 'rate_limited'
  | 'server'
  | 'config'
  | 'unknown';

export interface ApiErrorInfo {
  kind: ApiErrorKind;
  message: string;
  status?: number;
  /** Raw technical text for the "详情" section; never the primary message. */
  detail?: string;
}

const KINDS = new Set<ApiErrorKind>([
  'timeout',
  'unreachable',
  'auth',
  'forbidden',
  'not_found',
  'rate_limited',
  'server',
  'config',
  'unknown',
]);

/** Best-effort classification of an error thrown by a Tauri command. */
export function parseApiError(error: unknown): ApiErrorInfo {
  if (typeof error === 'object' && error !== null) {
    const value = error as Record<string, unknown>;
    if (typeof value.message === 'string') {
      const kind = typeof value.kind === 'string' && KINDS.has(value.kind as ApiErrorKind)
        ? (value.kind as ApiErrorKind)
        : 'unknown';
      return {
        kind,
        message: value.message,
        status: typeof value.status === 'number' ? value.status : undefined,
        detail: typeof value.detail === 'string' ? value.detail : undefined,
      };
    }
  }
  let message: string;
  try {
    message = error instanceof Error
      ? error.message
      : typeof error === 'string'
        ? error
        : JSON.stringify(error ?? '');
  } catch {
    message = String(error);
  }
  const status = /(?:^|\D)([45]\d\d)(?:\D|$)/.exec(message)?.[1];
  return {
    kind: classifyLegacyMessage(message),
    message,
    status: status ? Number(status) : undefined,
  };
}

function classifyLegacyMessage(message: string): ApiErrorKind {
  const statusMatch = /(?:^|\D)([45]\d\d)(?:\D|$)/.exec(message);
  const status = statusMatch?.[1];
  if (status === '401' || /登录已过期|未登录|unauthorized/i.test(message)) return 'auth';
  if (status === '403') return 'forbidden';
  if (status === '404') return 'not_found';
  if (status === '429') return 'rate_limited';
  if (status?.startsWith('5')) return 'server';
  if (/certificate|tls|ssl/i.test(message)) return 'config';
  if (/超时|timeout|timed out/i.test(message)) return 'timeout';
  if (/request failed|error sending request|failed to fetch|network ?error|连接|无法连接|dns|refused/i.test(message)) {
    return 'unreachable';
  }
  return 'unknown';
}

/** Whether the browser/OS reports no network. `navigator.onLine` is only a
 *  hint (it does not prove the relay is reachable), but it is the reliable
 *  signal for the "no network" wording. */
export function isBrowserOffline(): boolean {
  return typeof navigator !== 'undefined' && navigator.onLine === false;
}

export interface SyncErrorCopy {
  title: string;
  description: string;
  tone: 'offline' | 'warning' | 'error';
}

/** User-facing copy + tone for an error. Offline is deliberately neutral (not
 *  red): it is expected, self-healing, and not actionable beyond waiting. */
export function describeApiError(error: ApiErrorInfo): SyncErrorCopy {
  const networkish = error.kind === 'timeout' || error.kind === 'unreachable';
  if (isBrowserOffline() && networkish) {
    return {
      title: '当前无网络连接',
      description: '网络恢复后会自动重试',
      tone: 'offline',
    };
  }
  switch (error.kind) {
    case 'auth':
      return { title: '登录已过期', description: '请重新登录后继续同步', tone: 'warning' };
    case 'timeout':
      return { title: '连接云端服务超时', description: '请检查网络，稍后会自动重试', tone: 'warning' };
    case 'unreachable':
      return {
        title: '无法连接云端服务',
        description: '请检查网络连接，或确认同步服务器地址',
        tone: 'warning',
      };
    case 'forbidden':
      return { title: '没有访问权限', description: error.message || '当前账号无权执行此操作', tone: 'error' };
    case 'not_found':
      return {
        title: '同步服务接口不存在',
        description: '请确认服务器地址，或升级自建同步服务',
        tone: 'error',
      };
    case 'rate_limited':
      return { title: '云端服务繁忙', description: '请稍后重试', tone: 'warning' };
    case 'server':
      return {
        title: '云端服务暂时异常',
        description: error.status ? `HTTP ${error.status} · 稍后会自动重试` : '稍后会自动重试',
        tone: 'warning',
      };
    case 'config':
      return {
        title: '同步服务器配置有误',
        description: error.message || '请检查设置里的服务器地址',
        tone: 'error',
      };
    default:
      return { title: '操作失败', description: '请展开详情查看原因，或稍后重试', tone: 'error' };
  }
}

/** Text for the "复制诊断信息" action — includes the technical detail that is
 *  hidden from the primary message. */
export function diagnosticText(error: ApiErrorInfo): string {
  return [
    `时间: ${new Date().toLocaleString()}`,
    `类型: ${error.kind}`,
    error.status != null ? `HTTP: ${error.status}` : null,
    `消息: ${error.message}`,
    error.detail ? `详情: ${error.detail}` : null,
    `网络: ${isBrowserOffline() ? '离线' : '在线'}`,
  ]
    .filter(Boolean)
    .join('\n');
}
