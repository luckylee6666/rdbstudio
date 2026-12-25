import type { ConnectionConfig, DriverKind, NavicatImportPreview, SshConfig } from "@/types";

const VALID_DRIVERS: ReadonlySet<string> = new Set<DriverKind>([
  "sqlite",
  "postgres",
  "mysql",
  "redis",
  "iotdb",
  "mongodb",
]);

function stripSshSecrets(ssh?: SshConfig | null): SshConfig | null {
  if (!ssh || typeof ssh.host !== "string" || !ssh.host.trim()) return null;
  return {
    host: ssh.host.trim(),
    port: typeof ssh.port === "number" ? ssh.port : 22,
    username: typeof ssh.username === "string" ? ssh.username : "",
    auth: ssh.auth ?? null,
    key_path: ssh.key_path ?? null,
    password: null,
  };
}

/**
 * Serialize connections to a portable JSON document with all passwords and SSH
 * passphrases stripped.
 */
export function serializeConnectionsJson(list: ConnectionConfig[]): string {
  const sanitized = list.map((c) => ({
    name: c.name,
    driver: c.driver,
    host: c.host ?? null,
    port: c.port ?? null,
    database: c.database ?? null,
    username: c.username ?? null,
    file_path: c.file_path ?? null,
    color: c.color ?? null,
    pinned: !!c.pinned,
    group: c.group ?? null,
    ssl_mode: c.ssl_mode ?? null,
    read_only: !!c.read_only,
    ssh: stripSshSecrets(c.ssh),
  }));
  return JSON.stringify(
    {
      format: "rdbstudio-connections",
      version: 1,
      exported_at: new Date().toISOString(),
      connections: sanitized,
    },
    null,
    2
  );
}

/**
 * Parse a portable connections JSON export into an import preview with secrets
 * stripped and unknown driver kinds reported cleanly.
 */
export function parseConnectionsJson(raw: string): NavicatImportPreview {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (e) {
    throw new Error(`Invalid JSON: ${String(e)}`);
  }
  const items: unknown[] = Array.isArray(parsed)
    ? parsed
    : parsed &&
        typeof parsed === "object" &&
        Array.isArray((parsed as { connections?: unknown }).connections)
      ? ((parsed as { connections: unknown[] }).connections)
      : (() => {
          throw new Error("Expected a connections JSON array or { connections: [...] } object");
        })();

  const connections: ConnectionConfig[] = [];
  const unsupported = new Set<string>();

  for (const item of items) {
    if (!item || typeof item !== "object") continue;
    const rec = item as Record<string, unknown>;
    const driver = typeof rec.driver === "string" ? rec.driver.trim().toLowerCase() : "";
    if (!VALID_DRIVERS.has(driver)) {
      if (driver) unsupported.add(driver);
      continue;
    }
    const name =
      typeof rec.name === "string" && rec.name.trim()
        ? rec.name.trim()
        : `${driver}-connection`;
    const sshRaw =
      rec.ssh && typeof rec.ssh === "object"
        ? (rec.ssh as SshConfig)
        : null;
    connections.push({
      id: "",
      name,
      driver: driver as DriverKind,
      host: typeof rec.host === "string" ? rec.host : null,
      port: typeof rec.port === "number" && Number.isFinite(rec.port) ? rec.port : null,
      database: typeof rec.database === "string" ? rec.database : null,
      username: typeof rec.username === "string" ? rec.username : null,
      file_path: typeof rec.file_path === "string" ? rec.file_path : null,
      color: typeof rec.color === "string" ? rec.color : null,
      pinned: Boolean(rec.pinned),
      group: typeof rec.group === "string" ? rec.group : null,
      ssl_mode: typeof rec.ssl_mode === "string" ? rec.ssl_mode : null,
      read_only: Boolean(rec.read_only),
      ssh: driver === "sqlite" ? null : stripSshSecrets(sshRaw),
      password: null,
    });
  }

  return {
    connections,
    source_count: items.length,
    unsupported_types: Array.from(unsupported).sort(),
    password_count: 0,
    ssh_password_count: 0,
    http_tunnel_count: 0,
    unsupported_ssl_count: 0,
  };
}
