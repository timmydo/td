# Passkey storage primary

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

A measured TPM-PIN release may also hand the deployment the 34-byte
storage primary Name for a password notebook key bound to this TPM. The selector
obtains it only after proving or taking the lockout hierarchy and setting
its dictionary-attack policy on this boot. The proven Name must match
the object whose PIN unsealed the key that opened the volume. Any attempt to clear the TPM
suppresses the Name. The closed admission pipe may append this fixed-width
Name. td-kexec carries it in a separate mode-0400 archive member,
`td-passkey-primary`, preserving the admission record for older
deployments. During `admit`, a matching primary TPM admission allows the
deployment to publish the Name in root's private /run/td-admit directory.
The optional member carries no key, PIN or lockout authorization. Its
absence makes td-secret refuse to seal or unseal notebook keys of this
computer's TPM before asking for a PIN (td-secret/PORTABLE.md, "This
computer's TPM as a key"). td-tpm's `device_pin` module owns the Name's
admission, the device PIN codec and the lockout policy. A notebook key
derives its authValue in td-secret's domain and shares the TPM's
dictionary-attack counter with the volume's TPM PIN. A notebook step
leaves the last eight tries to the volume.
