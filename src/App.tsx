import { useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import './App.css'

function App() {
  const [greetMsg, setGreetMsg] = useState('')
  const [name, setName] = useState('')

  async function greet() {
    const msg = await invoke<string>('greet', { name })
    setGreetMsg(msg)
  }

  return (
    <main className="min-h-screen bg-background text-text-primary flex flex-col items-center justify-center p-4">
      <h1 className="text-4xl font-bold mb-8 text-primary">思库</h1>
      <p className="text-[#9CA3AF] mb-8">让灵感涌动</p>
      <div className="flex gap-2 mb-4">
        <input
          className="px-4 py-2 rounded bg-surface border border-surface-hover focus:border-focus outline-none"
          onChange={(e) => setName(e.currentTarget.value)}
          placeholder="输入你的名字"
        />
        <button
          className="px-4 py-2 rounded bg-primary text-primary-foreground hover:bg-primary-hover transition-colors"
          onClick={greet}
        >
          问候
        </button>
      </div>
      {greetMsg && <p className="text-lg">{greetMsg}</p>}
    </main>
  )
}

export default App
