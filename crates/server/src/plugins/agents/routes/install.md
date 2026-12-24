# Connect this machine to carrier

Instructions for an AI coding agent asked to "install the web proxy" for carrier.

1. Check `node --version` is 20 or newer. If Node is missing, install the LTS with
   the platform's package manager (ask the user before installing system packages).
2. At least one coding agent should be installed and logged in: `claude`, `codex`
   or `gemini`.
3. Run:

       npx -y github:comtihon/acp-web-proxy install {carrier}

   It returns at once and prints an approval number.
4. Tell the user the number and where to enter it ({where}). Only a signed-in
   carrier user may approve it. Never approve it yourself.
5. When the user says it is approved, run `acp-web-proxy status`: `connected`
   means done. `expired` or `denied`: run step 3 again for a new number.

Logs: `acp-web-proxy logs -n 50`. Remove: `acp-web-proxy uninstall --purge`.
