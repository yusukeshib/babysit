import { expect, test } from 'claude-code/testing'

import { elapsed, parseRows, summary } from '../hooks/register'

const BAND = {
  plugin: 'babysit',
  component: 'AbovePrompt',
  props: {
    hasSurvey: false,
    isCollapsed: false,
    isWorking: false,
    maxRows: 10,
    bodyColumns: 100,
    scroll: { offset: 0, bodyRows: 9 },
    view: {},
  },
} as const

const NOW = 1_800_000_000_000

const ran = (stdout: string) => ({
  value: { exitCode: 0, stdout, stderr: '', isStdoutTruncated: false, isStderrTruncated: false },
})

const WIDGET = JSON.stringify({
  items: [
    {
      kind: 'process',
      id: 'build',
      title: 'cargo build',
      link: 'babysit://open?host=local&session=build-abc123',
      startedAt: NOW - 5 * 60_000,
    },
    {
      kind: 'subagent',
      id: 'review',
      title: 'review the diff',
      link: 'babysit://open?host=ts%3A%2F%2Fgpu&session=review-abc123',
      host: 'ts://gpu',
      startedAt: NOW - 65 * 60_000,
    },
  ],
})

test('helpers', async () => {
  expect(elapsed(10_000)).toBe('<1m')
  expect(elapsed(12 * 60_000)).toBe('12m')
  expect(elapsed(65 * 60_000)).toBe('1h 05m')
  expect(summary([{ kind: 'process' }])).toBe('1 process running')
  expect(summary([{ kind: 'subagent' }, { kind: 'process' }, { kind: 'process' }])).toBe(
    '1 agent, 2 processes running',
  )
  expect(parseRows('not json')).toEqual([])
  expect(parseRows('{"items":[{"id":1}]}')).toEqual([])
  expect(parseRows(WIDGET).map(row => row.id)).toEqual(['build', 'review'])
})

test('the band lists running sessions with links, on every surface', async ($, on) => {
  const runs: string[][] = []
  on('process.hookEnv', () => ({ value: { CLAUDE_PID: '1' } }))
  on('process.run', (_, e) => {
    runs.push([...e.argv])
    return ran(WIDGET)
  })
  on('clock.now', () => ({ value: NOW }))
  on('clock.every', () => ({ value: undefined }))
  on('session.start', (_, e) => ({ cwd: e.cwd }))

  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  expect(runs[0]).toEqual(['babysit', 'claude', 'widget'])

  for (const surface of ['terminal', 'desktop'] as const) {
    const ui = await $.ui.mount({ ...BAND, surface })
    expect((await ui.find({ type: 'Text', text: /running/ }))?.text).toBe(
      'babysit · 1 agent, 1 process running',
    )
    // The terminal draws babysit:// as an OSC 8 link; the desktop app takes
    // only https: links and draws the id as plain text.
    if (surface === 'terminal') {
      expect(await ui.find({ type: 'Text', text: '─'.repeat(100) })).toBeDefined()
      const link = await ui.find({ type: 'Link', text: 'review' })
      expect(link?.props.href).toBe('babysit://open?host=ts%3A%2F%2Fgpu&session=review-abc123')
    } else {
      expect(await ui.find({ type: 'Text', text: /^─+$/ })).toBeUndefined()
      expect(await ui.find({ text: 'review' })).toBeDefined()
    }
    expect(await ui.find({ type: 'Text', text: '1h 05m' })).toBeDefined()
    expect(await ui.find({ type: 'Text', text: 'gpu' })).toBeDefined()
    await ui.unmount()
  }
})

test('nothing running leaves the band to the engine', async ($, on) => {
  on('process.hookEnv', () => ({ value: {} }))
  on('process.run', () => ran('{"items":[]}'))
  on('clock.every', () => ({ value: undefined }))
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  on('ui.render', ($, e) => {
    const { Text } = $.ui.resolve(e)
    return <Text>engine</Text>
  })
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  expect((await ui.find({ type: 'Text' }))?.text).toBe('engine')
  await ui.unmount()
})
