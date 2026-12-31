import type { Config } from 'tailwindcss'
import typography from '@tailwindcss/typography'

// Colors are CSS variables (RGB triplets, e.g. `--chat-accent: 25 195 125`)
// so the UI theme can be switched at runtime — see src/lib/theme.ts. The
// `<alpha-value>` placeholder keeps opacity modifiers (`bg-chat-accent/15`)
// working. Default values live in src/index.css `:root`.
const v = (name: string) => `rgb(var(${name}) / <alpha-value>)`

export default {
  content: ['./index.html', './src/**/*.{js,ts,jsx,tsx}'],
  theme: {
    extend: {
      colors: {
        background: v('--background'),
        surface: v('--surface'),
        'surface-hover': v('--surface-hover'),
        composer: v('--composer'),
        sidebar: v('--sidebar'),
        primary: v('--primary'),
        'primary-foreground': v('--primary-foreground'),
        'primary-hover': v('--primary-hover'),
        focus: v('--focus'),
        accent: v('--accent'),
        'text-primary': v('--text-primary'),
        'text-secondary': v('--text-secondary'),
        warning: v('--warning'),
        danger: v('--danger'),
        chat: {
          bg: v('--chat-bg'),
          surface: v('--chat-surface'),
          hover: v('--chat-hover'),
          border: v('--chat-border'),
          'border-light': v('--chat-border-light'),
          primary: v('--chat-primary'),
          secondary: v('--chat-secondary'),
          muted: v('--chat-muted'),
          accent: v('--chat-accent'),
          'accent-hover': v('--chat-accent-hover'),
          indicator: v('--chat-indicator'),
          code: v('--chat-code'),
        },
      },
      fontFamily: {
        sans: ['Inter', 'PingFang SC', 'Noto Sans SC', 'sans-serif'],
        serif: ['Times New Roman', 'Noto Serif SC', 'serif'],
      },
    },
  },
  plugins: [typography()],
} satisfies Config
