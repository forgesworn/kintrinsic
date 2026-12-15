// Which app an ask is really about, named from the guardian's own records.
//
// An ask carries the on-device identity the approval acts on (`appId`, the
// pkg) and a label the WARD wrote. On Linux `charter ask-to-open <pkg>
// [label]` takes both from the command line, so "Open BBC Bitesize?" could
// sign a hold for com.roblox.Client. The heading therefore comes from what
// the guardian's side knows about the pkg, never from the ask's label; that
// label is only ever shown quoted, as what the ward called it.

import { cleanWardText } from "./wardText";
import type { Child, ChildRequest } from "./types";
import type { DeviceStatus } from "../wire/status";
import { catalogLookup } from "../data/appCatalog";
import { humanLabelFor, isCmdlineIdentity } from "./launchSignatures";

export interface AskedApp {
  /** The heading name: the guardian's own name for the pkg, else the pkg. */
  name: string;
  /** The identity an approval acts on. */
  pkg: string;
  /** Whether to show `pkg` beside `name` (not when they match, and never a
   *  raw `cmdline:` needle). */
  showPkg: boolean;
  /** The ward's own label, when it says something else. Ward-written:
   *  show it only as quoted text. */
  wardLabel?: string;
}

const WARD_LABEL_MAX = 60;

/**
 * The guardian-side name for `pkg`: the curated catalogue, the launch
 * signatures, the guardian's own app rules, then the device's reported
 * inventory (asking device first). A ward-writable inventory entry is skipped,
 * since the ward can name it anything. Undefined when nothing knows it.
 */
export function trustedAppName(
  pkg: string,
  child: Child | undefined,
  deviceStatus: Record<string, DeviceStatus>,
  deviceId?: string,
): string | undefined {
  const curated = catalogLookup(pkg);
  if (curated) return curated.label;
  const signature = humanLabelFor(pkg);
  if (signature) return signature;
  if (!child) return undefined;
  for (const p of child.policies) {
    if (p.scope.kind === "app" && p.scope.appId === pkg && p.scope.label) return p.scope.label;
  }
  const devices = [...child.devices].sort((a, b) => Number(b.id === deviceId) - Number(a.id === deviceId));
  for (const d of devices) {
    if (!d.devicePubkey) continue;
    const hit = deviceStatus[d.devicePubkey]?.apps?.find((a) => a.pkg === pkg && !a.userInstalled && a.label);
    if (hit) return hit.label;
  }
  return undefined;
}

/** The app an app.open / install / run ask is about; undefined when the ask
 *  carries no pkg. */
export function askedApp(
  req: Pick<ChildRequest, "appId" | "appLabel" | "deviceId">,
  child: Child | undefined,
  deviceStatus: Record<string, DeviceStatus>,
): AskedApp | undefined {
  const pkg = req.appId;
  if (!pkg) return undefined;
  const trusted = trustedAppName(pkg, child, deviceStatus, req.deviceId);
  const name = (trusted && cleanWardText(trusted).trim()) || pkg;
  // Stored asks from before labels were cleaned on arrival are cleaned here.
  const raw = req.appLabel === undefined ? undefined : cleanWardText(req.appLabel).trim();
  const wardLabel =
    raw && raw !== name && raw !== pkg
      ? raw.length > WARD_LABEL_MAX
        ? `${raw.slice(0, WARD_LABEL_MAX)}…`
        : raw
      : undefined;
  return { name, pkg, showPkg: name !== pkg && !isCmdlineIdentity(pkg), ...(wardLabel ? { wardLabel } : {}) };
}

/** "Roblox (com.roblox.Client)", or the bare pkg when nothing names it. */
export function askedAppText(a: AskedApp): string {
  return a.showPkg ? `${a.name} (${a.pkg})` : a.name;
}

/** ` — they called it “BBC Bitesize”`, or empty. */
export function wardLabelNote(a: AskedApp): string {
  return a.wardLabel ? ` — they called it “${a.wardLabel}”` : "";
}
