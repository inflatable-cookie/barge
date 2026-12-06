/** Format a byte count into a concise IEC unit string (B, KiB, MiB, GiB, TiB). */
export function formatBytes(bytes: number): string {
  const kib = 1024;
  const mib = kib * 1024;
  const gib = mib * 1024;
  const tib = gib * 1024;
  if (bytes >= tib) {
    return `${(bytes / tib).toFixed(1)} TiB`;
  }
  if (bytes >= gib) {
    const value = bytes / gib;
    return `${value >= 100 ? value.toFixed(0) : value.toFixed(1)} GiB`;
  }
  if (bytes >= mib) {
    const value = bytes / mib;
    return `${value >= 100 ? value.toFixed(0) : value.toFixed(1)} MiB`;
  }
  if (bytes >= kib) {
    return `${(bytes / kib).toFixed(0)} KiB`;
  }
  return `${bytes} B`;
}

/** Format a remaining duration in milliseconds using surface duration units (s, m, h). */
export function formatRemainingMs(ms: number): string {
  const totalSeconds = Math.max(0, Math.ceil(ms / 1000));
  if (totalSeconds < 60) {
    return `${totalSeconds}s`;
  }
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  if (minutes < 60) {
    return seconds > 0 ? `${minutes}m ${seconds}s` : `${minutes}m`;
  }
  const hours = Math.floor(minutes / 60);
  const remMinutes = minutes % 60;
  return remMinutes > 0 ? `${hours}h ${remMinutes}m` : `${hours}h`;
}

/** Format an uptime in seconds into a concise duration string. */
export function formatUptime(secs: number): string {
  if (secs < 60) {
    return `${secs}s`;
  }
  const minutes = Math.floor(secs / 60);
  if (minutes < 60) {
    return `${minutes}m`;
  }
  const hours = Math.floor(minutes / 60);
  const remMinutes = minutes % 60;
  if (hours < 24) {
    return remMinutes > 0 ? `${hours}h ${remMinutes}m` : `${hours}h`;
  }
  const days = Math.floor(hours / 24);
  const remHours = hours % 24;
  return remHours > 0 ? `${days}d ${remHours}h` : `${days}d`;
}

/** Tauri rejects with strings; browser APIs can reject with Error objects. */
export function describeError(reason: unknown): string {
  return reason instanceof Error ? reason.message : String(reason);
}

export function countLabel(count: number, singular: string, plural = `${singular}s`): string {
  return `${count} ${count === 1 ? singular : plural}`;
}
