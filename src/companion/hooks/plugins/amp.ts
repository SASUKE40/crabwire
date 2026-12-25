// crabwire for Amp. Reports threads to the companion on this computer and brings crabwire messages into them.
// Written by `crabwire hook amp --install-plugin`; run that again to update it.
import type { PluginAPI } from '@ampcode/plugin'
import { type ChildProcess, spawn } from 'node:child_process'
import { accessSync, constants, statSync } from 'node:fs'
import { basename, delimiter, isAbsolute, join } from 'node:path'
import { createInterface } from 'node:readline'

export const description = 'Shows Amp threads in crabwire and answers crabwire messages in them.'

const REPORT_LIMIT_MS = 950
const IDLE_LIMIT_MS = 30 * 60 * 1000

type Wake = { text: string; conversation: string }
type Report = { event: string; text?: string; conversation?: string }
type Session = {
	id: string
	running: boolean
	/** The wake whose turn is running. */
	current?: Wake
	/** At most one wake that came while a turn was running. */
	next?: Wake
	reader?: ChildProcess
	timer?: ReturnType<typeof setTimeout>
}

function findProgram(): string | undefined {
	for (const dir of (process.env.PATH ?? '').split(delimiter)) {
		if (!isAbsolute(dir)) continue
		const file = join(dir, 'crabwire')
		try {
			accessSync(file, constants.X_OK)
			if (statSync(file).isFile()) return file
		} catch {}
	}
}

/** Text of the last assistant message, whatever kinds of blocks surround it. */
function lastAnswer(messages: readonly unknown[]): string {
	const last = [...messages].reverse().find((m) => (m as { role?: string }).role === 'assistant')
	const content = (last as { content?: unknown } | undefined)?.content
	if (typeof content === 'string') return content
	if (!Array.isArray(content)) return ''
	return content
		.filter((block) => block?.type === 'text' && typeof block.text === 'string')
		.map((block) => block.text)
		.join('\n')
}

export default function (amp: PluginAPI): void {
	const program = findProgram()
	if (!program) return
	const sessions = new Map<string, Session>()

	const report = (session: Session, details: Report): Promise<void> =>
		new Promise((resolve) => {
			const child = spawn(program, ['hook', 'amp'], { stdio: ['pipe', 'ignore', 'ignore'] })
			const timer = setTimeout(() => child.kill(), REPORT_LIMIT_MS)
			const finish = () => {
				clearTimeout(timer)
				resolve()
			}
			child.on('error', finish)
			child.on('exit', finish)
			child.stdin.on('error', () => {})
			child.stdin.end(JSON.stringify({ session: session.id, dir: basename(process.cwd()), ...details }))
		})

	const startWake = async (session: Session, wake: Wake): Promise<void> => {
		session.current = wake
		try {
			await amp.threads.get(session.id as never).appendUserMessage({ type: 'user-message', content: wake.text })
		} catch {
			session.current = undefined
			await report(session, { event: 'done', conversation: wake.conversation })
		}
	}

	const listen = (session: Session): void => {
		if (session.reader) return
		const reader = spawn(program, ['hook', 'amp', '--wakes', session.id], { stdio: ['ignore', 'pipe', 'ignore'] })
		session.reader = reader
		const closed = () => {
			if (session.reader === reader) session.reader = undefined
		}
		reader.on('error', closed)
		reader.on('exit', closed)
		createInterface({ input: reader.stdout }).on('line', (line) => {
			let wake: Wake
			try {
				wake = JSON.parse(line)
			} catch {
				return
			}
			if (typeof wake?.text !== 'string' || typeof wake.conversation !== 'string') return
			touch(session)
			if (session.running || session.current) session.next = wake
			else void startWake(session, wake)
		})
	}

	const end = async (session: Session): Promise<void> => {
		if (sessions.get(session.id) !== session) return
		sessions.delete(session.id)
		clearTimeout(session.timer)
		session.reader?.kill()
		await report(session, { event: 'ended' })
	}

	const touch = (session: Session): void => {
		clearTimeout(session.timer)
		session.timer = setTimeout(() => void (session.running ? touch(session) : end(session)), IDLE_LIMIT_MS)
		session.timer.unref?.()
	}

	const open = (id: string): Session => {
		let session = sessions.get(id)
		if (!session) {
			session = { id, running: false }
			sessions.set(id, session)
		}
		touch(session)
		listen(session)
		return session
	}

	amp.on('session.start', (event) => {
		void report(open(event.thread.id), { event: 'start' })
	})

	amp.on('agent.start', (event) => {
		const session = open(event.thread.id)
		session.running = true
		void report(session, { event: 'working' })
	})

	amp.on('agent.end', async (event) => {
		const session = open(event.thread.id)
		session.running = false
		const wake = session.current
		session.current = undefined
		// An empty conversation says that this was the user's own turn, so it never answers a wake.
		const conversation = wake?.conversation ?? ''
		if (event.status === 'done') {
			await report(session, { event: 'done', text: lastAnswer(event.messages), conversation })
		} else {
			await report(session, wake ? { event: 'done', conversation } : { event: 'idle' })
		}
		const next = session.next
		session.next = undefined
		if (!next) return
		session.current = next
		// Every continuation was asked for by a message, so the limit for runaway plugins does not fit here.
		return { action: 'continue', userMessage: next.text, maxContinuations: 100 }
	})

	amp.onDispose(async () => {
		await Promise.all([...sessions.values()].map(end))
	})
}
