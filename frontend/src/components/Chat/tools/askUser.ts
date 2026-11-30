import { decodeAskUserOption } from '../../../services/protocol'
import { toolCallIsTerminal } from '../../../services/types'
import type {
  AskUserOption,
  AskUserQuestion,
  ConversationBlock,
  PendingAskUserQuestion,
} from '../../../services/types'
import {
  arrayValue,
  asRecord,
  boolValue,
  stringValue,
  type JsonRecord,
} from './helpers'

export type { AskUserOption, AskUserQuestion } from '../../../services/types'

export interface AskUserInput {
  questions: AskUserQuestion[]
  metadata?: { source?: string }
}

export interface AskUserOutput {
  questions: AskUserQuestion[]
  answers: Record<string, string>
  autoSelected?: boolean
}

export function remainingAutoSelectSeconds(
  pending: PendingAskUserQuestion,
  monotonicNow: number
): number | null {
  if (pending.autoSelectAt === undefined || pending.serverTime === undefined) {
    return null
  }
  const elapsed = Math.max(0, monotonicNow - pending.receivedAtMonotonic)
  return Math.max(
    0,
    Math.ceil((pending.autoSelectAt - pending.serverTime - elapsed) / 1000)
  )
}

function parseOption(raw: unknown): AskUserOption | null {
  try {
    const option = decodeAskUserOption(raw)
    return {
      ...option,
      recommended: option.recommended === true,
    }
  } catch {
    return null
  }
}

function parseQuestion(raw: unknown): AskUserQuestion | null {
  const obj = asRecord(raw)
  if (typeof obj.question !== 'string' || typeof obj.header !== 'string') {
    return null
  }
  const options = arrayValue(obj, 'options')
    .map(parseOption)
    .filter((o): o is AskUserOption => o != null)
  if (options.length < 2) return null
  return {
    question: obj.question,
    header: obj.header,
    options,
    multiSelect: boolValue(obj, 'multiSelect') === true,
  }
}

export function parseAskUserInput(
  args: JsonRecord | undefined
): AskUserInput | null {
  if (!args) return null
  const questions = arrayValue(args, 'questions')
    .map(parseQuestion)
    .filter((q): q is AskUserQuestion => q != null)
  if (questions.length === 0) return null
  const meta = asRecord(args.metadata)
  const source = stringValue(meta, 'source') || undefined
  return {
    questions,
    metadata: source ? { source } : undefined,
  }
}

export function parseAskUserOutput(text: string): AskUserOutput | null {
  const trimmed = text.trim()
  if (!trimmed.startsWith('{')) return null
  try {
    const obj = asRecord(JSON.parse(trimmed) as unknown)
    if (obj.status === 'awaiting_user_input') return null
    const answers = asRecord(obj.answers)
    const answerEntries = Object.entries(answers).filter(
      ([, v]) => typeof v === 'string'
    ) as [string, string][]
    if (answerEntries.length === 0) return null
    const questions = arrayValue(obj, 'questions')
      .map(parseQuestion)
      .filter((q): q is AskUserQuestion => q != null)
    return {
      questions,
      answers: Object.fromEntries(answerEntries),
      autoSelected: boolValue(obj, 'autoSelected') === true,
    }
  } catch {
    return null
  }
}

type AskUserBlock = Extract<ConversationBlock, { kind: 'toolCall' }>

export function isPendingAskUser(block: AskUserBlock): boolean {
  return block.name === 'askUser' && !toolCallIsTerminal(block.status)
}

export function pendingAskUserHasVisibleBlock(
  blocks: ConversationBlock[],
  pending: PendingAskUserQuestion
): boolean {
  return blocks.some(
    (block) =>
      block.kind === 'toolCall' &&
      block.id === pending.callId &&
      isPendingAskUser(block)
  )
}

export function recoveredAskUserBlock(
  pending: PendingAskUserQuestion
): AskUserBlock {
  const argumentsJson = {
    questions: pending.questions,
    ...(pending.metadata ? { metadata: pending.metadata } : {}),
  }
  return {
    kind: 'toolCall',
    id: pending.callId,
    name: 'askUser',
    arguments: JSON.stringify(argumentsJson),
    argumentsJson,
    text: '',
    status: 'running',
  }
}

export function askUserSummary(
  block: AskUserBlock,
  args: JsonRecord
): string | undefined {
  if (block.name !== 'askUser') return undefined
  const input = parseAskUserInput(args)
  if (!input) return undefined
  const first = input.questions[0]
  return [
    block.name,
    first.header,
    input.questions.length === 1
      ? '1 question'
      : `${input.questions.length} questions`,
  ].join(' · ')
}
