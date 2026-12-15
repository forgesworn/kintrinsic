import { Button } from "../components/ui";

/**
 * How a parent turns on parent approval.
 *
 * "Set up on this phone" is the plain, recommended choice: the key is made and
 * kept right here, with no other app. Signet is for the few people who
 * already run it, so it sits under a collapsed "Other ways" section instead
 * of competing for the same attention. Heartwood is not offered: there is no
 * transport for it yet, so choosing it could only pretend to sign.
 */
export default function ApprovalSetupChoices({
  busy,
  onLocal,
  onSignet,
}: {
  busy: boolean;
  onLocal: () => void;
  onSignet: () => void;
}) {
  return (
    <div className="stack">
      <Button block disabled={busy} onClick={onLocal}>
        Set up on this phone
      </Button>
      <details>
        <summary style={{ cursor: "pointer", fontWeight: 600 }}>
          Other ways (for people who already use Signet)
        </summary>
        <div className="stack" style={{ marginTop: 12 }}>
          <p className="card-sub" style={{ margin: 0 }}>
            Signet is a separate app that keeps your key and asks you to
            confirm each change.
          </p>
          <Button variant="secondary" block disabled={busy} onClick={onSignet}>
            Set up with Signet
          </Button>
        </div>
      </details>
    </div>
  );
}
