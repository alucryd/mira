import { deleteJson, fetchJson, postJson } from "./http"

// User management (admin) and password change/reset.
export const usersApi = {
  listMcpKeys: () =>
    fetchJson<
      {
        id: string
        name: string
        access: "read-only" | "read-write"
        created_at: number
        expires_at: number | null
      }[]
    >("/api/auth/mcp-keys"),

  createMcpKey: (body: {
    name: string
    current_password: string
    access: "read-only" | "read-write"
    expires_in_days: number | null
  }) => postJson<{ key: string }>("/api/auth/mcp-keys", body),

  revokeMcpKey: (id: string) => deleteJson(`/api/auth/mcp-keys/${id}`),

  listUsers: () =>
    fetchJson<
      {
        id: number
        username: string
        is_admin: boolean
        last_login_at: number
      }[]
    >("/api/auth/users"),

  createUser: (username: string, password: string, is_admin: boolean) =>
    postJson<{ id: number; username: string; is_admin: boolean }>(
      "/api/auth/users",
      { username, password, is_admin }
    ),

  deleteUser: (id: number) => deleteJson(`/api/auth/users/${id}`),

  // Change the logged-in user's own password (verifies the current one).
  changePassword: (current_password: string, new_password: string) =>
    postJson<{ ok: boolean }>("/api/auth/change-password", {
      current_password,
      new_password,
    }),

  // Admin: set a new password for any user (no current password needed).
  resetUserPassword: (id: number, new_password: string) =>
    postJson<{ ok: boolean }>(`/api/auth/users/${id}/password`, {
      new_password,
    }),
}
