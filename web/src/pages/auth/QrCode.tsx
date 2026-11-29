// TODO(#1727): draws nothing scannable yet. web/ has no QR encoder, and adding a
// dependency waits for the maintainer's choice; this file is the only seam.
export function QrCode(_props: { value: string }) {
  return <p className="note warn">The QR code cannot be drawn yet.</p>;
}
