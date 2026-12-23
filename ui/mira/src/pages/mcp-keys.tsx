import { Check, Copy, KeySquare } from "lucide-react"
import { useState } from "react"

import { Button } from "@/components/ui/button"
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card"
import { Checkbox } from "@/components/ui/checkbox"
import { ConfirmButton } from "@/components/ui/confirm-button"
import { Input } from "@/components/ui/input"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { api } from "@/lib/api"
import { useAuth } from "@/lib/auth-context"
import { useAsync, useDocumentTitle } from "@/lib/hooks"

function expiry(seconds: number | null) {
  if (seconds === null) return "Never expires"
  const date = new Date(seconds * 1000)
  return `${date.getTime() <= Date.now() ? "Expired" : "Expires"} ${date.toLocaleDateString()}`
}

export function McpKeysPage() {
  useDocumentTitle("MCP API keys")
  const { user } = useAuth()
  const [revision, setRevision] = useState(0)
  const { data: keys, loading, error } = useAsync(api.listMcpKeys, [revision])
  const [writes, setWrites] = useState(false)
  const [days, setDays] = useState("never")
  const [saving, setSaving] = useState(false)
  const [secret, setSecret] = useState("")
  const [copied, setCopied] = useState(false)
  const [message, setMessage] = useState("")

  async function create(event: React.FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const form = new FormData(event.currentTarget)
    setMessage("")
    setSaving(true)
    try {
      const result = await api.createMcpKey({
        name: String(form.get("name")).trim(),
        current_password: String(form.get("password")),
        access: writes ? "read-write" : "read-only",
        expires_in_days: days === "never" ? null : Number(days),
      })
      setSecret(result.key)
      setCopied(false)
      setWrites(false)
      setDays("never")
      setRevision((r) => r + 1)
    } catch (e) {
      setMessage(
        e instanceof Error && e.message.startsWith("API error 403")
          ? "Check your current password and permissions."
          : "Could not create the key. Check the name and try again."
      )
    } finally {
      setSaving(false)
    }
  }

  return (
    <div className="mx-auto max-w-2xl space-y-6 p-6">
      <div>
        <h1 className="text-2xl font-semibold tracking-tight">MCP API keys</h1>
        <p className="text-sm text-muted-foreground">
          Connect a gateway or agent to <code>/mcp</code> with your account's
          permissions. Keys stay valid when you log out.
        </p>
      </div>
      <Card>
        <CardHeader>
          <CardTitle>{secret ? "Save your API key" : "Create a key"}</CardTitle>
        </CardHeader>
        <CardContent>
          {secret ? (
            <div className="space-y-3">
              <p className="text-sm">
                Copy this key now. You won't be able to see it again.
              </p>
              <div className="flex items-center gap-2">
                <Input
                  aria-label="New MCP API key"
                  className="font-mono"
                  readOnly
                  value={secret}
                  onFocus={(e) => e.target.select()}
                />
                <Button
                  variant="outline"
                  onClick={async () => {
                    try {
                      await navigator.clipboard.writeText(secret)
                      setCopied(true)
                    } catch {
                      setMessage("Select the key and copy it manually.")
                    }
                  }}
                >
                  {copied ? <Check /> : <Copy />}
                  {copied ? "Copied" : "Copy"}
                </Button>
              </div>
              <Button
                onClick={() => {
                  setSecret("")
                  setMessage("")
                }}
              >
                Done
              </Button>
            </div>
          ) : (
            <form onSubmit={create} className="space-y-4 text-sm">
              <div className="grid gap-4 sm:grid-cols-2">
                <label className="grid gap-2">
                  Name
                  <Input
                    name="name"
                    required
                    maxLength={80}
                    pattern=".*\S.*"
                    placeholder="agentgateway"
                  />
                </label>
                <div className="grid gap-2">
                  <label htmlFor="expiry">Expiration</label>
                  <Select value={days} onValueChange={setDays}>
                    <SelectTrigger id="expiry" className="w-full">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="never">Never</SelectItem>
                      {[30, 90, 365].map((n) => (
                        <SelectItem key={n} value={String(n)}>
                          {n} days
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>
              </div>
              {user?.is_admin && (
                <label className="flex items-center gap-2">
                  <Checkbox
                    checked={writes}
                    onCheckedChange={(v) => setWrites(v === true)}
                  />
                  Allow changes when the server is in read-write mode
                </label>
              )}
              <label className="grid gap-2">
                Current password
                <Input
                  type="password"
                  autoComplete="current-password"
                  name="password"
                  required
                />
              </label>
              <Button type="submit" disabled={saving}>
                <KeySquare />
                {saving ? "Creating…" : "Create key"}
              </Button>
            </form>
          )}
          {message && (
            <p role="alert" className="mt-3 text-sm text-destructive">
              {message}
            </p>
          )}
        </CardContent>
      </Card>
      <section className="space-y-2">
        <h2 className="font-semibold">Your keys</h2>
        {error ? (
          <p role="alert">Could not load keys.</p>
        ) : loading ? (
          <p>Loading…</p>
        ) : !keys?.length ? (
          <p className="text-sm text-muted-foreground">No keys yet.</p>
        ) : (
          keys.map((key) => (
            <div
              key={key.id}
              className="flex items-center justify-between gap-4 rounded-lg border p-4"
            >
              <div className="min-w-0">
                <p className="text-sm font-medium wrap-anywhere">{key.name}</p>
                <p className="text-xs text-muted-foreground">
                  {key.access === "read-write" ? "Read and write" : "Read only"}{" "}
                  · Created {new Date(key.created_at * 1000).toLocaleString()} ·{" "}
                  {expiry(key.expires_at)}
                </p>
              </div>
              <ConfirmButton
                variant="outline"
                size="sm"
                destructive
                dialogTitle={`Revoke ${key.name}?`}
                dialogDescription="Clients using this key will lose access immediately."
                confirmLabel="Revoke"
                onConfirm={async () => {
                  try {
                    await api.revokeMcpKey(key.id)
                    setMessage("")
                    setRevision((r) => r + 1)
                  } catch {
                    setMessage("Could not revoke this key. Try again.")
                  }
                }}
              >
                Revoke
              </ConfirmButton>
            </div>
          ))
        )}
      </section>
    </div>
  )
}
