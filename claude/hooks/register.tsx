// The session band: the babysit sessions this Claude session started that are
// still running, one row each above the prompt, as pi's session widget shows
// them. `babysit claude widget` (run with the session's hook environment, so
// it finds this Claude process's state) gives the rows; pressing a session's
// id opens its babysit:// URL in babysit-app. The module opens it itself
// (`open`, `xdg-open`) rather than drawing an OSC 8 link, which a terminal
// may hold behind a modifier and a confirmation for a custom scheme.
import { atom, read, update } from 'claude-code'
import type { Register } from 'claude-code'

import type { SessionRow } from '../types'

const POLL_MS = 3000
// Change the tag when a row's fields change: it declines what an earlier
// version stored, which outlives a reload.
const rows = atom({ plugin: 'babysit', key: 'rows' } as const, [], { shape: 'rows-1' })
// The current minute, so elapsed times redraw about once a minute.
const minute = atom({ plugin: 'babysit', key: 'minute' } as const, 0)

/** How long a session has run, to the minute: `<1m`, `12m`, `1h 05m`. */
export function elapsed(ms: number): string {
  const minutes = Math.floor(Math.max(0, ms) / 60_000)
  if (minutes < 1) return '<1m'
  if (minutes < 60) return `${minutes}m`
  return `${Math.floor(minutes / 60)}h ${String(minutes % 60).padStart(2, '0')}m`
}

/** The header: `1 agent, 2 processes running`. */
export function summary(list: readonly Pick<SessionRow, 'kind'>[]): string {
  const count = (kind: string) => list.filter(row => row.kind === kind).length
  const parts: [number, string][] = [
    [count('subagent'), 'agent'],
    [count('process'), 'process'],
  ]
  return `${parts
    .filter(([n]) => n > 0)
    .map(([n, noun]) => `${n} ${noun}${n === 1 ? '' : noun === 'process' ? 'es' : 's'}`)
    .join(', ')} running`
}

/** `babysit claude widget` output as rows; anything else is no rows. */
export function parseRows(stdout: string): SessionRow[] {
  try {
    const items: unknown = JSON.parse(stdout)?.items
    if (!Array.isArray(items)) return []
    return items.filter(
      (item): item is SessionRow =>
        typeof item?.id === 'string' &&
        typeof item?.kind === 'string' &&
        typeof item?.title === 'string' &&
        typeof item?.link === 'string' &&
        typeof item?.startedAt === 'number',
    )
  } catch {
    return []
  }
}

/** The command that opens a URL on this machine's system, if it has one. */
export function opener(sysname: string): string | undefined {
  if (sysname === 'Darwin') return 'open'
  if (sysname === 'Linux') return 'xdg-open'
  return undefined
}

const same = (a: readonly SessionRow[], b: readonly SessionRow[]) => JSON.stringify(a) === JSON.stringify(b)

export const register: Register = on => {
  // Set at session.start, which a reload runs again.
  let openCommand: string | undefined

  on('session.start', async ($, e, next) => {
    openCommand = opener((await $.session.machine()).sysname)
    const env = await $.process.hookEnv()
    let polling = false
    const poll = async () => {
      if (polling) return
      polling = true
      try {
        const out = await $.process.run(['babysit', 'claude', 'widget'], { env })
        const fresh = out.exitCode === 0 ? parseRows(out.stdout) : []
        await update($, rows, list => (same(list, fresh) ? list : fresh))
        const now = Math.floor((await $.clock.now()) / 60_000)
        await update($, minute, m => (m === now ? m : now))
      } catch {
        // babysit missing or the session ending: the band keeps what it had.
      } finally {
        polling = false
      }
    }
    void poll()
    $.clock.every(POLL_MS, () => void poll())
    return next(e)
  })

  on('ui.render', { component: 'AbovePrompt' }, async ($, e, next) => {
    const list = await read($, rows)
    if (e.props.hasSurvey || list.length === 0) return next(e)
    // Read to redraw as the minute turns; the time itself is the clock's.
    await read($, minute)
    const now = await $.clock.now()
    const { Box, Button, Text } = $.ui.resolve(e)
    // The terminal draws the band unframed; other surfaces frame it.
    const isTerminal = e.surface === 'terminal'
    // A press opens the URL on this machine: only for the surfaces on it.
    const open = (e.surface === 'terminal' || e.surface === 'desktop') && openCommand
    const id = (row: SessionRow) => <Text color="suggestion">{row.id}</Text>
    return (
      <Box flexDirection="column">
        {/* A rule sets the unframed band off from the transcript. */}
        {isTerminal && <Text dimColor wrap="truncate-end">{'─'.repeat(Math.max(1, e.props.bodyColumns))}</Text>}
        <Text dimColor wrap="truncate-end">
          babysit · {summary(list)}
        </Text>
        {list.map(row => (
          <Box key={row.id} flexDirection="row" gap={2}>
            <Box flexGrow={1} flexShrink={1}>
              <Text wrap="truncate-end">
                <Text dimColor>{row.kind === 'subagent' ? '@' : '$'}</Text> {row.title}
              </Text>
            </Box>
            <Box flexShrink={0} gap={2}>
              {open ? (
                <Button
                  key={`open:${row.id}`}
                  plain
                  onPress={() => void $.process.run([open, row.link]).catch(() => undefined)}
                >
                  {id(row)}
                </Button>
              ) : (
                id(row)
              )}
              {row.host && <Text dimColor>{row.host.replace(/^ts:\/\//, '')}</Text>}
              <Text dimColor>{elapsed(now - row.startedAt)}</Text>
            </Box>
          </Box>
        ))}
      </Box>
    )
  })
}
