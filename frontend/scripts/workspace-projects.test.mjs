import assert from 'node:assert/strict'
import { isSameWorkspaceDir } from '../../target/frontend-workspace-projects/lib/workspacePaths.js'
import {
  partitionSessionsByWorkspace,
  resolveNewConversationTarget,
} from '../../target/frontend-workspace-projects/components/Sidebar/projectFolderOrder.js'

// ── isSameWorkspaceDir ──

{
  assert.equal(
    isSameWorkspaceDir(
      'C:\\Users\\Alice\\.astrcode\\workspace\\',
      'c:/Users/Alice/.astrcode/workspace'
    ),
    true
  )
  assert.equal(
    isSameWorkspaceDir(
      '\\\\?\\E:\\astrcodey\\workspace',
      'e:/astrcodey/workspace/'
    ),
    true
  )
  assert.equal(
    isSameWorkspaceDir(
      '/home/alice/.astrcode/workspace/',
      '/home/alice/.astrcode/workspace'
    ),
    true
  )
  assert.equal(
    isSameWorkspaceDir(
      '/home/Alice/.astrcode/workspace',
      '/home/alice/.astrcode/workspace'
    ),
    false
  )
  assert.equal(isSameWorkspaceDir(null, '/tmp/workspace'), false)
  assert.equal(isSameWorkspaceDir('/tmp/workspace', undefined), false)
}

// ── partitionSessionsByWorkspace ──

{
  const defaultDir = 'C:\\Users\\Alice\\.astrcode\\workspace'
  const sessions = [
    {
      sessionId: 's-proj-old',
      workingDir: 'E:\\repo-a',
      title: 'old project',
      createdAt: '2026-01-01T00:00:00Z',
      updatedAt: '2026-01-02T00:00:00Z',
      phase: 'idle',
      firstUserMessage: 'old project',
    },
    {
      sessionId: 's-free-older',
      workingDir: 'c:/Users/Alice/.astrcode/workspace/',
      title: 'older chat',
      createdAt: '2026-01-01T00:00:00Z',
      updatedAt: '2026-01-03T00:00:00Z',
      phase: 'idle',
      firstUserMessage: 'older chat',
    },
    {
      sessionId: 's-free-newer',
      workingDir: 'C:\\Users\\Alice\\.astrcode\\workspace',
      title: 'newer chat',
      createdAt: '2026-01-04T00:00:00Z',
      updatedAt: '2026-01-05T00:00:00Z',
      phase: 'idle',
      firstUserMessage: 'newer chat',
    },
  ]

  const { projectlessSessions, projectGroups } = partitionSessionsByWorkspace(
    sessions,
    defaultDir
  )
  assert.deepEqual(
    projectlessSessions.map((item) => item.sessionId),
    ['s-free-newer', 's-free-older']
  )
  assert.deepEqual([...projectGroups.keys()], ['E:\\repo-a'])
}

// ── resolveNewConversationTarget ──

{
  const defaultDir = '/home/alice/.astrcode/workspace'
  const projectSession = {
    sessionId: 's-proj',
    workingDir: '/work/demo',
    title: 'demo',
    createdAt: '2026-01-01T00:00:00Z',
    updatedAt: '2026-01-02T00:00:00Z',
    phase: 'idle',
    firstUserMessage: 'demo',
  }
  const freeSession = {
    sessionId: 's-free',
    workingDir: '/home/alice/.astrcode/workspace',
    title: 'chat',
    createdAt: '2026-01-03T00:00:00Z',
    updatedAt: '2026-01-04T00:00:00Z',
    phase: 'idle',
    firstUserMessage: 'chat',
  }

  // Setting enabled: always creates projectless conversation even when in a project.
  assert.deepEqual(
    resolveNewConversationTarget({
      defaultWithoutProject: true,
      defaultWorkspaceDir: defaultDir,
      sessions: [projectSession],
      workingDir: '/work/demo',
      activeSessionId: 's-proj',
    }),
    { kind: 'projectless' }
  )

  // Setting disabled + active project session: inherits project.
  assert.deepEqual(
    resolveNewConversationTarget({
      defaultWithoutProject: false,
      defaultWorkspaceDir: defaultDir,
      sessions: [projectSession, freeSession],
      workingDir: '/work/demo',
      activeSessionId: 's-proj',
    }),
    { kind: 'project', workingDir: '/work/demo' }
  )

  // Setting disabled + active projectless session: stays projectless.
  assert.deepEqual(
    resolveNewConversationTarget({
      defaultWithoutProject: false,
      defaultWorkspaceDir: defaultDir,
      sessions: [projectSession, freeSession],
      workingDir: defaultDir,
      activeSessionId: 's-free',
    }),
    { kind: 'projectless' }
  )

  // Setting disabled + no sessions at all: prompts user.
  assert.deepEqual(
    resolveNewConversationTarget({
      defaultWithoutProject: false,
      defaultWorkspaceDir: defaultDir,
      sessions: [],
      workingDir: null,
      activeSessionId: null,
    }),
    { kind: 'prompt-user' }
  )
}

console.log('workspace-projects tests passed')
