// The pairing QR code. Its value carries the pairing secret (control-api.md §The
// QR payload): it is drawn and nothing else, never as text or an attribute.

import { QRCodeSVG } from "qrcode.react";

export function QrCode({ value }: { value: string }) {
  return (
    // Level M suits a clean screen at ~100 characters; the 4-module quiet zone
    // and the dark-on-light pair are what a scanner needs on the dark card.
    <QRCodeSVG
      className="device-qr"
      value={value}
      size={256}
      level="M"
      marginSize={4}
      bgColor="var(--on-accent)"
      fgColor="var(--core)"
      title="QR code to scan with Photon"
    />
  );
}
