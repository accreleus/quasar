/**
 * The way out of an "Agent journal review" hold after a database restore (#1865).
 * No mock covers it: built from Modal, Button and .note, as the recovery-hold
 * release in settings/IdleApplyPolicy.tsx is.
 * semantics: control-api.md "Accepting restored journal history".
 */

import { useState } from "react";
import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import { Button } from "../../../components/Button";
import { Modal } from "../../../components/Modal";
import { ResourceStates } from "../../../components/ResourceStates";
import { useAdminAction } from "../../../lib/resource/action";
import { useResource } from "../../../lib/resource/react";

/** The line's own control. The dialog loads only once it is opened. */
export function JournalReviewAction({ hostId }: { hostId: string }) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <Button className="ml2 mt1" variant="ghost" size="sm" onClick={() => setOpen(true)}>Review entries</Button>
      {open && <JournalReviewModal hostId={hostId} onClose={() => setOpen(false)} />}
    </>
  );
}

function JournalReviewModal({ hostId, onClose }: { hostId: string; onClose: () => void }) {
  const resource = useResource<adminApi.JournalReview>({
    label: "the agent journal review",
    fetch: ({ token, signal }) => adminApi.getHostJournalReview(token, hostId, signal),
  }, [hostId]);
  const [acknowledged, setAcknowledged] = useState(false);
  const accept = useAdminAction<[string], adminApi.JournalReview>(
    (review) => resource.mutate(({ token }) => adminApi.acceptHostRestoredJournal(token, hostId, review), (_, result) => result),
    {
      success: "Journal history accepted. The host takes new sessions again once its agent's journal is checked, usually within a few seconds.",
      failure: (error) => error instanceof ApiError ? error.message : "Could not accept the journal history.",
      onSuccess: onClose,
      // The list is what the server refused: show the current one before another try.
      onFailure: () => { setAcknowledged(false); void resource.refresh(); },
    },
  );
  const review = resource.data;
  const entries = review?.entries ?? [];
  return (
    <Modal
      open
      onClose={onClose}
      title="Agent journal review"
      footer={<>
        <Button variant="ghost" onClick={onClose}>Close</Button>
        <Button
          variant="danger"
          disabled={!review?.review || !acknowledged || accept.pending !== null}
          onClick={() => { if (review?.review) void accept.run(review.review); }}
        >
          Accept as restored history
        </Button>
      </>}
    >
      <ResourceStates loading={resource.loading} error={resource.errorMessage} loadingLabel="Loading the journal entries…" />
      {review && review.state !== "quarantined" && (
        <p className="hint">This host's journal is no longer held for review.</p>
      )}
      {review?.state === "quarantined" && entries.length === 0 && (
        <p className="note warn">
          The agent's journal and this database disagree in a way that accepting history cannot settle.
          Nothing here can release the hold.
        </p>
      )}
      {review?.state === "quarantined" && entries.length > 0 && (
        <>
          <p>
            This host's agent recorded {entries.length === 1 ? "a restart change" : `${entries.length} restart changes`} that
            this database has no record of. That is expected after the database was restored from an earlier backup.
          </p>
          <ul>
            {entries.map((entry) => (
              <li key={entry.attempt_id}>
                {entry.group} revision {entry.revision}, {entry.phase.replaceAll("_", " ")}
                <span className="sub"> · <span className="cell-id">{entry.attempt_id}</span></span>
              </li>
            ))}
          </ul>
          {review.review ? (
            <>
              <div className="note warn">
                <strong>Accept only if you restored this database.</strong> Quasar then treats these entries as
                history. No setting changes and nothing runs on the host. If the saved configuration differs from
                what the host runs, it shows as pending for you to review and approve.
              </div>
              <label className="check">
                <input type="checkbox" checked={acknowledged} onChange={(e) => setAcknowledged(e.target.checked)} />
                <span>I restored this database from an earlier backup.</span>
              </label>
            </>
          ) : (
            <p className="note warn">
              An entry above is unfinished or uncertain, so these cannot be accepted. An unfinished change
              settles when the agent finishes it: check again then.
            </p>
          )}
        </>
      )}
    </Modal>
  );
}
