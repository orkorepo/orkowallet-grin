# Changelog

## 0.3.4 – 2026-12-27 · Lighter and tidier

- **Much lighter while it is open.** The interface used to check its scroll button on every frame; it now rests when nothing changes. In our measurement of the idle page, main-thread work went from about 24 ms to under 1 ms per second
- **Fewer requests to public nodes.** The node panel asks only for what is new: two small requests while the tip is the same (it was 14 every 15 seconds), and just the new headers after a block. With the window minimised or in the tray it asks less often still, and is fresh again as soon as you open it
- **Lighter built-in node.** Node statistics, which walk the chain folder, are taken half as often, and the node panel's animations rest while another window is in front
- **Steadier CoinGecko and CoinMarketCap prices.** The wallet asks one request at a time and keeps to the services' request limits. If a source is busy, its last price (up to an hour old) stays on screen and the source is asked again after a minute
- **Top bar on small screens.** Settings and the window buttons always stay fully visible; on narrow screens the price takes the shorter form
- **A tidier Settings icon.** The ring sits exactly in the middle of the gear
- **Android: room for the system bars.** The top bar, bottom tabs, windows and lock screen keep clear of the status bar, the navigation buttons and the camera cutout, in portrait and landscape
- **Fast sync in the node panel.** The progress in percent, the downloaded size and a Stop button now show in the left panel, right where the sync was started
- **A node panel for every window size.** Click a section title (Header, Block, Data, Peers, Blocks) to fold or open it; the wallet remembers your choice. The panel scrolls when the window is small, and the Peers and Blocks lists always keep room for their rows
- **Paste the whole recovery phrase anywhere.** A full phrase lands in order from word 1, whichever box has the cursor, and also when no box is selected
- **The bundled Tor first, Arti as a backup.** The wallet looks for its own Tor in more places. Only when the files are really missing does the built-in Arti step in, so the wallet still opens; a notice and the Tor card say so and explain how to return to the bundled Tor

## 0.3.3 – 2026-12-10 · Easier everyday use

- **A summary before every payment.** "Send" now first shows the recipient (with the name from the address book), the method, the amount, the network fee worked out by the wallet, the total that leaves the wallet and its approximate BTC/USDT value. Nothing is sent before "Confirm and send"; "Back" returns to the form
- **Payment requests (invoices).** Receive → "Ask for a set amount (payment request)" creates a Slatepack that asks for an amount; the payer sees the amount before paying, and their reply comes back to you to finish. A request cannot be paid by mistake as an ordinary Slatepack
- **Address book.** Save recipients with a name (Settings → General, or "Save address" in Send) and pick them in Send. Kept per network
- **Notes on transactions.** Add a short note to any transaction; it shows in the list and goes into the CSV export
- **Grin price in the top bar** and the approximate value in BTC or USDT under the balance and in Send. On by default (USDT); Settings → General chooses the unit and the source: Orkoswap (last trade), CoinGecko or CoinMarketCap. When the chosen source cannot be reached the Orkoswap price is shown with a warning
- **Payment proof check.** Settings → Backup → "Verify a payment proof": the wallet checks that the transaction is on the chain and that both signatures are valid, and says when this wallet sent or received it
- **View key.** Settings → Backup shows the wallet's view key after the password (it shows the balance and incoming money, it cannot spend)
- **Watch-only wallets.** "Watch-only wallet" in the wallet list adds a wallet by its view key. It opens like a wallet, with its balance, approximate value and incoming coins, and a clear note that it can only be watched; there is no Send. The chain is read straight from the nodes, no recovery phrase is needed
- **Outputs.** Settings → Backup lists every output of the wallet with its amount, block and state
- **QR from a picture.** "Read from QR" in Send and in the Slatepack window takes a photo or a screenshot (the camera on Android) and fills in the address and amount, or the Slatepack text
- **Slatepack files.** Every Slatepack can be saved as a `.slatepack` file in Downloads, and the Slatepack window opens such files (grin-wallet and Grim use the same files)
- **`grin:` links (Windows).** An option in Settings → General lets `grin:` payment links on websites open OrkoWallet with Send filled in; you still confirm before anything is sent. Registered for the current user only
- **Settings backup.** Export the address book, notes, node list and preferences to one file and import it on another device. It holds no keys and no passwords
- **Run your own node: one simple window.** Two choices, sync from the network or quick start from a community snapshot (about 4.3 GB, checked against its checksum), a warning when disk space is low, and the chain data folder (desktop) behind one click. Existing chain data can be moved to the new folder without downloading it again. Settings → Node opens the same window and shows the snapshot download progress
- **Light node mode** (Settings → Node): fewer peer connections, for small computers
- **Share my node** (Settings → Node, off by default): other people's wallets can use your node's wallet port; the management part stays password protected
- **Disk space guard.** The built-in node stops cleanly with a notification when less than 2 GB of disk space is left, and does not start until there is room
- **Stopping the node** answers at once; the node panel shows how long it has been stopping and why (it finishes its current step so the chain data stays intact)
- **Sync estimate.** While the node syncs, the panel shows the time left
- **A notification when the node has caught up** with the chain
- **The node introduces itself** to other nodes as "MW/Grin 5.5.2 (Orko 0.3.3)", so the network can see which wallet a node belongs to
- **Recovery phrase: copy and paste.** The phrase can be copied (the clipboard is cleared again after a short time), and the check step accepts a pasted phrase
- **Backup reminder** on the wallet card until the recovery phrase has been shown and checked
- **Update notice.** An optional check (Settings → General) tells you when a new release is on GitHub
- **Node panel memory fix.** While a new node synced its headers, the "blocks" card kept adding hidden rows (grin repeats the genesis block until the chain is long enough), so the window could grow to about 1 GB and use a lot of processor time over a few hours. Repeated entries are now shown once and every stale row is removed; the panel also keeps updating after a failed call, shows at most 40 peers, and its "alive" animation no longer repaints the page
- **Easier to read:** the balance boxes line up, Settings → About shows the running version, and Send by Slatepack no longer shows the address book row
- New texts translated into all six languages

## 0.3.2 – 2026-11-24 · The big update

- **Linux.** The desktop app is now built for Linux (`.deb`, `.rpm`, `.AppImage`, `.tar.gz`) by the same public GitHub workflow as Windows, with the same features. (macOS is not part of this release.) Tor comes from the Tor Project's permanent archive (the old download address only keeps the newest releases): pinned SHA-256 for Windows, the Tor Project's GPG-signed hash list for Linux. Opening the log folder and the kernel link work on every desktop.
- **Remove an account from the list.** Settings → Wallet → Accounts: "Remove from list" only hides an account (its money and address stay; "Show hidden accounts" brings it back). Deleting a wallet stays a separate step with its own warning
- **Fast sync (optional).** Settings → Node → "Fast sync" downloads a recent pruned snapshot published by community servers (the public Grin Node Toolkit list, newest first, nothing older than 5 days), checks it against the server's published SHA-256 while downloading, unpacks it and starts the built-in node, which then only catches up the last days. The download resumes after interruptions and can be stopped. It never starts by itself; if anything fails the existing chain data stays and the normal P2P sync works as before. Thanks to noobvie for the suggestion (issue #1).
- **Quicker follow of the chain.** The wallet looks at the chain tip (every 10 s, every 5 s while a payment waits for its first confirmation; half as often on a phone) and refreshes the moment a block arrives, even with the window hidden. Confirmations and coins another copy of the wallet spent show within seconds, and the short scan for the change that came back starts at once. Sending first asks the node, so only coins that are still yours are picked.
- **Fingerprint unlock (Android).** Settings → Security → "Open the wallet with my fingerprint" (off by default). The password stays encrypted in the phone's secure hardware and is released by your fingerprint, on the lock screen and when opening a wallet. The password always keeps working; adding a new fingerprint to the phone switches the feature off by itself.
- **Lighter on the phone and on batteries.** Tor now checks its own address far less often when everything works (and backs off when the network is down), the app asks the background less often (on a phone and on the desktop) and not at all while the window is minimised or in the tray (notifications and receiving payments carry on in the background), and Tor runs as a plain client with reduced idle traffic on Android.
- **Kernel line.** Entries found by a scan or marked "Spent on another device" say that the kernel is only recorded on the device that made the transaction.
- **Calmer transaction details.** A transaction opens with what matters (state, amount, fee, date); the technical fields (inputs/outputs, id, kernel) sit under "Details". Notes are shorter.
- **Phone: pull down to refresh** the wallet, the wallet list or the node panel
- **Connection mode in Settings → General** as well (With Tor / Slatepack only), not only on the Tor card
- **Repair (rescan) on testnet** also offers the years (counted back from the chain height)
- Fixed: Android closed but did not start again after a network change, a connection repair or closing a wallet during a scan; it now restarts by itself
- Fixed: the Settings window could scroll sideways on the desktop
- Fixed: the health dots in the node list were always grey
- On the phone, the "Wallet settings" and "Node settings" buttons now open the list of settings categories first (the category you asked for is marked), instead of jumping straight into it
- **More public nodes in the pool**, offered by the community: `api.grin.money` and `api.grinnode.org` (mainnet), `testapi.grin.money` (testnet). Health ordering and failover work as before (thanks to noobvie, issue #1)
- Fixed: a click on the text next to a drop-down could open the system's own grey list, which ignores the theme; the real list is now always the themed one
- Fixed: in the drop-down lists (years, language, node and so on) the list moved by itself when the mouse rested on a half-visible row at its edge, and changed the marked row; now only the keyboard scrolls the list, the mouse just marks the row
- Fixed: the progress bar of the scan of old transactions went up and down; it now only goes forward, and the "minutes left" estimate is steady (it follows the speed of the last minutes and only counts down)
- **One Settings window, in categories.** Settings, Wallet settings and Node settings are now a single window with the same eight categories on the desktop and the phone: General, Wallet, Security, Sending, Node, Backup, Maintenance and repair, About. On the desktop the categories are on the left; on the phone Settings opens as a list of categories, a tap opens one, the back arrow returns. The wallet card shows only the transactions, with a "Wallet settings" button that opens Settings → Wallet (name, accounts, delete). The node connection is chosen with three large options in Settings → Node
- **Android: "Close wallet" in the notification.** The ongoing notification has a button that closes the wallet and Tor cleanly and quits the app. Settings → General has the same button on the phone
- **Android: fixed scrolling.** On the phone the last part of long pages (wallet settings, the transaction list and others) stayed hidden behind the bottom tabs and could not be scrolled into view. Pages now scroll to the end, and a round button shows when a page goes on below (at the bottom it takes you back to the top)
- **Android: the kernel link opens Grin Scan** in the browser (it did nothing before)
- **Node panel:** "Node settings", "Run your own node" and the hash buttons are now clearly buttons (large on the phone)
- **"Max" is instant:** the amount is worked out when the Send window opens, from the wallet's own records; sending still checks it against the node
- **Repair (rescan)** now starts with the current year selected (the fastest choice); "from the start" is the last option. Importing with a recovery phrase still starts with "I don't know: from the start"
- Transactions found by a chain scan (after importing with the recovery phrase, or a rescan) are labelled "Found by scan" instead of "Received", with a note: a scan cannot see outgoing payments, so a restored wallet, or the same wallet used on a second device, shows only what that device knows
- **Same wallet on two devices: "Spent on another device".** Grin keeps a payment's history only on the device that made it. When money of this wallet is spent on another device (same recovery phrase), the history now shows a "Spent on another device" entry with the amount and when this device noticed it (outputs noticed together form one entry; the recipient and fee are only known on the other device). A short background scan then looks for the change, which appears as "Found by scan". A warning on the balance card explains the risks of keeping the same wallet open on two devices and suggests a separate account on the second one. Detection compares the outputs the chain shows as spent with the inputs of this device's own sends (from their stored transaction files), so this device's own payments are never reported
- **Slatepack only mode (no Tor).** The Tor card has a switch: "With Tor" or "Slatepack only". In Slatepack only mode Tor does not run at all (no onion service, no Tor sends, no reply over Tor, no automatic Tor restarts, no "Tor lost" notifications); payments go and come as Slatepack texts, and the Send window offers only Slatepack. The choice is saved and applies at once to the open wallet (with the integrated Arti engine, when the wallet is opened again). The node connection still uses the internet
- New texts translated into all six languages

## 0.3.1 – 2026-11-20

- **Import = recovery phrase.** "Import" now takes the recovery phrase (it used to take a wallet folder). The words go into numbered boxes (12, 15, 18, 21 or 24), with a **Paste** button that spreads a copied phrase over the boxes by itself (numbers and line breaks are ignored); a **Clear** button empties them
- **Restore = wallet folder** (desktop only), renamed "Restore from folder". The phone app only has Import, the folder option is gone there
- **Lock and Log out work differently.** Lock puts the whole app behind the password (the wallet keeps running). Log out no longer locks or closes anything: it takes you to the wallet list while the wallet stays open in the background (Tor and receiving keep working, also the Android service); "Enter" on the list returns to it without a password, "Close" closes it completely. Opening or creating another wallet closes the one waiting in the background. The lock screen has a "Close wallet" link for a forgotten password
- Auto-lock can now be set to 3, 6 or 12 hours. It also applies while a wallet waits in the background
- Logging out while a chain scan runs no longer restarts the app
- Desktop: the Close (X) button now asks whether to quit completely or minimize (to the tray), with a "don't ask again" box; the choice can be changed in Settings → General
- Android: new app icon (the Orko ghost on black) instead of the placeholder; the Paste button reads the clipboard through Android directly
- New texts translated into all six languages


## 0.3.0 – 2026-11-20

- **Android app (first release).** The same wallet now runs on Android phones (arm64, Android 7 and newer) as a signed APK on the Releases page. Tor is built in (the official Tor Expert Bundle for Android), so sending and receiving over Tor works the same way as on the desktop
- Android keeps receiving in the background: while a wallet is open a small ongoing notification ("OrkoWallet is running") keeps the app and its Tor address alive, also with the screen off and in Android's deep sleep. The Back button sends the app to the background instead of closing it. Logging out of the wallet stops the service. Payment and Tor notifications work on Android; Android asks for the notification permission the first time you open a wallet
- **Recovery phrase in Settings → Backup.** A new "Recovery phrase" box shows the words after you type your password, with a clear warning (write it on paper, no screenshots, anyone who knows it can take the money). The window is hidden from screen capture while the words are visible; on Android the screen is protected against screenshots and screen recording at that moment. It is also still available under Wallet settings → Security
- Fixed: the cards in Wallet settings (and other panels) could be wider than the window when the window was made smaller, so a button or a drop-down was cut off or the page scrolled sideways. They now always fit, on the desktop at any window size and on phones
- Tor on the desktop is more robust while the window sits in the system tray: tor is started again by itself if it stops, it is restarted with fresh circuits when the computer wakes from sleep, the clean restart of an unreachable address can now repeat (at most every 15 minutes) instead of once per session, and Windows is asked not to put the wallet and its Tor into power-saving ("efficiency") mode
- The "keep running in the system tray" option is hidden on phones, where it has no meaning
- New texts translated into all six languages

## 0.2.0 – 2026-11-18

- New black-and-yellow look (Grin colours) is now the default. The blue Orko colours stay available under Settings → General → Colour; light and dark themes work with both. The app icon and the logo inside the app follow the new colours
- Desktop notifications: a payment arrives or is confirmed, your payment is confirmed, and the Tor address stops answering for a minute (and again when it is back). Switch each on or off in Settings → General; "Send a test notification" shows how they look. Amounts are not shown while the wallet is locked. They work while the window is hidden in the tray
- System tray: the close button hides the window to the tray and the wallet keeps running, receiving and notifying; right-click the tray icon to open or quit. A one-time notice explains it. Can be switched off in Settings → General (then the close button quits as before)
- Transaction details: an icon next to the kernel opens it in the Grin Scan block explorer (mainnet, default browser)
- Smaller window: opens at 1180 × 740 and can be made much smaller (down to 480 × 600). Below about 1140 px wide the interface switches to a compact one-column layout with bottom tabs (Wallet, Tor, Node) and touch-sized controls; the window buttons stay. This is also the basis for a phone version
- New texts translated into all six languages

## 0.1.3 – 2026-11-17

- Deleting a wallet is now recoverable: its encrypted key file is kept for 30 days in a "Recently deleted" list on the wallet screen, from where it can be restored (the balance is scanned again) or removed for good. If the key file cannot be copied first, the deletion is cancelled
- Settings → Repair → Connection diagnosis: checks the internet connection, the computer clock, whether the network lets Tor through, Tor's own state and known problems in the log, then suggests the next step; the result can be copied for a bug report. It changes nothing and sends no wallet data
- New texts translated into all six languages

## 0.1.2 – 2026-11-16

- Settings → Repair: reset the Tor connection (forgets Tor's saved state) and restart the app; wallets and balances are not touched
- Tor restarts from a clean state on its own once if the wallet address stays unreachable for four minutes; a hint appears on the Tor card after about two and a half minutes
- A leftover tor.exe on the same data folder is stopped before Tor starts
- Only one copy of the app can run; a second launch brings the first window to the front
- Unfinished Slatepack exchanges can be continued from the transaction list: the text can be copied again and the recipient's reply pasted to finish
- A wallet can be deleted from the wallet list without opening it (confirm with the wallet name)
- Publisher shown in the file properties is now "Orko"

## 0.1.1

- New wallets can be created with a 12- or 24-word recovery phrase (restore already accepted 12 to 24 words)
- "Max" button in Send: sends the whole spendable balance, the network fee is taken from it
- Settings: number of confirmations needed to spend (1 to 10, default 10), one setting for all wallets
- Drop-down lists follow the light and dark theme
- Settings → About: Donate
- Minimum wallet password length is 4 characters

## 0.1.0 – first public release

- Wallet core on the official grin-wallet 5.5.1 / grin 5.5.2 libraries
- Built-in Tor (0.4.9) with obfs4 / Snowflake / webtunnel bridges; send and receive over Tor, with automatic retry when the recipient is offline
- Public node pool with failover and health ordering, or the built-in node
- Multiple wallets and accounts, mainnet / testnet, restore from phrase, import grin-wallet / Grim folders
- Slatepack send and receive, transaction history with paging, CSV export, wallet backup
- Screen lock with auto-lock and brute-force throttle, recovery-phrase screen protected from screen capture
- Interface in six languages: Türkçe, English, Deutsch, Français, Русский, 简体中文
- Windows installer (NSIS, per-user)
