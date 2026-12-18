"use strict";
const form = document.querySelector("#passkey");
const button = form.querySelector("button");
const statusLine = document.querySelector("#status");
const bytes = text => Uint8Array.from(atob(text), c => c.charCodeAt(0));
const encode = data => btoa(String.fromCharCode(...new Uint8Array(data)))
    .replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");

button.addEventListener("click", async () => {
    button.disabled = true;
    statusLine.textContent = "Follow the instructions on your device.";
    try {
        const challenge = bytes(form.dataset.challenge);
        const host = location.hostname;
        const handle = form.dataset.handle;
        const userVerification = "required";
        const timeout = 120000;
        let fields;
        if (handle) {
            const credential = await navigator.credentials.create({publicKey: {
                challenge, timeout, attestation: "none",
                rp: {id: host, name: "td-forge"},
                user: {id: bytes(handle), name: "Integrator", displayName: "Integrator"},
                pubKeyCredParams: [{type: "public-key", alg: -7}],
                authenticatorSelection: {residentKey: "required", requireResidentKey: true, userVerification}
            }});
            const response = credential.response;
            fields = [response.clientDataJSON, response.getAuthenticatorData()];
        } else {
            const credential = await navigator.credentials.get({publicKey: {
                challenge, timeout, rpId: host, userVerification
            }});
            const response = credential.response;
            fields = [response.clientDataJSON, response.authenticatorData,
                      credential.rawId, response.userHandle, response.signature];
        }
        const value = fields.map(encode).join(".");
        if (value.length + "passkey=".length > 1024) {
            statusLine.textContent = "This passkey response is too large. Use SSH pairing.";
            return;
        }
        form.querySelector("input").value = value;
        form.submit();
    } catch {
        statusLine.textContent = "Passkey unavailable or cancelled. Try again or use SSH pairing.";
        button.disabled = false;
    }
});
