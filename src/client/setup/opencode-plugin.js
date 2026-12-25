// Written by `brain setup opencode`, it adds the brain context and the code map to a session
import { execFile } from "node:child_process"

const LIMIT_MS = 3000

function brainContext(directory, session) {
  return new Promise((resolve) => {
    execFile(
      "brain",
      ["context", "--hook", "--cwd", directory, "--session", session],
      { timeout: LIMIT_MS, maxBuffer: 1 << 20 },
      (error, stdout) => {
        resolve(error ? "" : stdout.trim())
      },
    )
  })
}

export const BrainMap = async ({ directory }) => {
  const seen = new Set()

  return {
    "experimental.chat.system.transform": async (input, output) => {
      const id = input.sessionID
      if (!id || seen.has(id)) {
        return
      }

      seen.add(id)
      const text = await brainContext(directory, id)
      if (text) {
        output.system.push(text)
      }
    },
  }
}
