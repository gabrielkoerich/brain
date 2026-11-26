// Written by `brain setup pi`, it adds the brain context and the code map to the system prompt
import { execFile } from "node:child_process"

const LIMIT_MS = 3000
const RACE_MS = 1500

function brainContext(directory: string): Promise<string> {
  return new Promise((resolve) => {
    execFile(
      "brain",
      ["context", "--hook", "--cwd", directory],
      { timeout: LIMIT_MS, maxBuffer: 1 << 20 },
      (error, stdout) => {
        resolve(error ? "" : stdout.trim())
      },
    )
  })
}

export default function (pi: any) {
  let pending: Promise<string> | undefined

  pi.on("session_start", async (_event: any, ctx: any) => {
    pending = brainContext(ctx?.cwd ?? process.cwd())
  })

  pi.on("before_agent_start", async (event: any) => {
    if (!pending) {
      return undefined
    }

    const none = new Promise<string>((resolve) => setTimeout(() => resolve(""), RACE_MS))
    const text = await Promise.race([pending, none])
    if (!text) {
      return undefined
    }

    return { systemPrompt: `${event.systemPrompt}\n\n${text}` }
  })
}
