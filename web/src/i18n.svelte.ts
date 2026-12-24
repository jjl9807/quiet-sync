import { ApiError } from './api'

export type Language = 'en' | 'zh'
const saved = document.cookie.match(/(?:^|; )quiet_language=(en|zh)(?:;|$)/)?.[1]
export const locale = $state<{ language: Language }>({
  language: saved === 'zh' || saved === 'en' ? saved : navigator.language.startsWith('zh') ? 'zh' : 'en',
})

export function t(en: string, zh: string) {
  return locale.language === 'zh' ? zh : en
}

export function setLanguage(language: Language) {
  locale.language = language
  document.documentElement.lang = t('en', 'zh-CN')
  document.cookie = 'quiet_language=' + language + '; Max-Age=31536000; Path=/; SameSite=Lax'
}

export function date(time: number) {
  return new Intl.DateTimeFormat(t('en-US', 'zh-CN'), {
    dateStyle: 'medium',
    timeStyle: 'short',
  }).format(time)
}

export function size(bytes: number) {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB', 'EiB']
  let i = 0
  while (bytes >= 1024 && i < units.length - 1) {
    bytes /= 1024
    i++
  }
  return (
    new Intl.NumberFormat(t('en-US', 'zh-CN'), { maximumFractionDigits: 1 }).format(bytes) +
    ' ' +
    units[i]
  )
}

export function message(error: unknown): string {
  if (error instanceof ApiError) {
    switch (error.status) {
      case 400:
        return t('Check your details and try again.', '请检查填写的内容后重试。')
      case 401:
        return t('Your session expired. Sign in again.', '登录已过期，请重新登录。')
      case 403:
        return t(
          'This action is unavailable. Refresh the page and try again.',
          '此操作暂时不可用，请刷新页面后重试。',
        )
      case 404:
        return t('This item is no longer available.', '此项目已不可用。')
      case 409:
        return t(
          'The account or library has changed. Refresh the page and try again.',
          '账户或笔记库已更新，请刷新页面后重试。',
        )
      case 410:
        return t('This item has expired.', '此项目已过期。')
      case 429:
        return t('Too many attempts. Try again in a minute.', '操作过于频繁，请一分钟后重试。')
    }
  }
  return t('Unable to reach the service. Try again.', '暂时无法连接服务，请重试。')
}
