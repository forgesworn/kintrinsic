export {};

declare global {
  interface Window {
    /** Injected by the Kintrinsic carrier APK's WebView shell (CarrierBridge).
     *
     *  Everything added after the first release is OPTIONAL, and must be
     *  feature-detected rather than assumed: the shell around this page only
     *  changes when a new APK is installed, so a current page routinely runs
     *  inside an old shell. `roster` (ward naming) and `version` (self-report,
     *  `{"versionName","versionCode"}` as JSON) are both absent on shells
     *  older than the release that added them — calling them must degrade to
     *  a no-op or null, never throw. */
    CharterCarrier?: {
      batterySettings?: () => string;
      setBatterySettings?: (json: string) => void;
      provision: (json: string) => void;
      roster?: (json: string) => void;
      version?: () => string;
      isCarrier: () => boolean;
      /** D2 self-update: stage `url` (https Blossom mirror), pin `sha256`,
       *  raise the system install confirm. Returns "started" | "busy". */
      installUpdate?: (url: string, sha256: string) => string;
      /** `{"phase":"idle|downloading|verifying|waiting-user|done|failed","error":string|null}` */
      installState?: () => string;
      /** Local-network delivery (design: docs/local-network-design.md). Every
       *  method below is OPTIONAL — older APKs lack them, a plain browser has
       *  no bridge at all — and returns/accepts JSON strings. Prefer the typed
       *  wrappers in `./localLink`, which feature-detect and never throw.
       *  `{"v":1,"available":bool,"listening":bool,"sessions":[{"machine":hex,"since":unix}]}` */
      localInfo?: () => string;
      /** `{"state":"sent"|"queued"|"rejected"|"unavailable"}` */
      localSend?: (recipientHex: string, wrapJson: string) => string;
      /** `{"<wrapId>":{"state":…,"at":unix,"machine":hex}}` */
      localDelivery?: (wrapIdsJson: string) => string;
      /** `[{"id":wrapId,"machine":hex,"wrap":{…},"receivedAt":unix}]` */
      localInbox?: () => string;
      localConsume?: (idsJson: string) => void;
      /** Emergency alerts: `{"notifications":bool,"channel":bool}`, whether the
       *  app's notifications are on and whether the Emergencies channel is on.
       *  OPTIONAL: absent on an older shell. Prefer `./emergencyAlerts`. */
      emergencyAlertState?: () => string;
      /** Opens the Emergencies channel's system settings (or the app's
       *  notification settings when notifications are off altogether). */
      openEmergencyAlertSettings?: () => void;
      /** Save a key backup through the system document picker. Returns
       *  "started" | "busy". OPTIONAL: absent on an older shell. Prefer
       *  `./backupFile`. */
      saveBackup?: (text: string, fileName: string) => string;
      /** `{"phase":"idle|picking|saved|cancelled|failed","error":string|null}` */
      saveBackupState?: () => string;
    };
  }
}
