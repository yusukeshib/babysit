/** One row of the session band: a running babysit session this Claude started. */
export type SessionRow = {
  /** "process" or "subagent". */
  kind: string
  /** The id the model uses. */
  id: string
  title: string
  /** babysit:// URL that opens the session in babysit-app. */
  link: string
  /** The tailnet host, absent for this machine. */
  host?: string
  /** Epoch milliseconds. */
  startedAt: number
}

declare module 'claude-code' {
  interface PluginState {
    babysit: { rows: Shaped<SessionRow[]>; minute: number }
  }
}
