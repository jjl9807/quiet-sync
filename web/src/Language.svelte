<script lang="ts">
  import { Globe, ChevronDown } from '@lucide/svelte'
  import { locale, setLanguage, t, type Language } from './i18n.svelte'
</script>

<label class="language">
  <Globe size={16} />
  {t('English', '简体中文')}
  <ChevronDown size={14} />
  <select
    title={t('Language', '语言')}
    aria-label={t('Language', '语言')}
    value={locale.language}
    onchange={(e) => setLanguage(e.currentTarget.value as Language)}
  >
    <option value="en">English</option>
    <option value="zh">简体中文</option>
  </select>
</label>
