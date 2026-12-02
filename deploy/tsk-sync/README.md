# tsk-sync on a VM

This setup can start an empty workspace or import a frozen copy of a local board.

1. Build `tsk-sync` with `cargo build --release --features sync-server --bin tsk-sync`.
   Install it at `/usr/local/bin/tsk-sync`. Install Nginx and the `sqlite3` CLI.
2. Create the unprivileged system user and group `tsk-sync`. Install the supplied
   `.toml` and `nginx.conf` in `/etc/tsk-sync/`, all systemd units
   in `/etc/systemd/system/`, and `tsk-sync-backup` at `/usr/local/libexec/tsk-sync-backup`.
3. Reload systemd and enable `tsk-sync-proxy.service` and `tsk-sync-backup.timer`.
   The proxy starts the authority. Route HTTPS to port 8787, not 17878.
   Nginx buffers complete requests before passing them to the single authority worker.
   Keep response buffering off for `/events`. Its upstream connection uses HTTP/1.1.
4. Issue each client's token as the `tsk-sync` service user. Store it in the client's
   private `sync.toml`. Leave port 8000 and the stable board alone.

On exe.dev, keep the VM private. Browser requests use the VM's normal sign-in
on port 8787. For CLI use from another host, use a private SSH tunnel and set the
client endpoint to its loopback port. For example:

```sh
ssh -N -L 127.0.0.1:8787:127.0.0.1:8787 user@vm.exe.xyz
```

Set `endpoint = "http://127.0.0.1:8787"` in the CLI's `sync.toml`. The tsk bearer
token is still required through the tunnel.

For the phone board, issue a dedicated `--read` token for viewing, or a write
token to enable task actions. Open `/` on the HTTPS ingress. This does not
change the desktop terminal at port 8000.

The daily SQLite online backup goes to `/var/lib/tsk-sync/backups/`. The timer retains
roughly two weeks. A backup contains tasks and bearer-token hashes. Don't put it in Git
or make it available through the HTTP proxy. Copy it to an approved private off-VM
backup destination; the timer only produces the local copy.

On Unix, the authority database must be a private regular file. If startup refuses its
permissions, stop the authority and set the file to mode `0600` before starting it again.

## Import a local board

1. Stop local writers for the final copy. Put `tsk.json` and its sibling `trash.jsonl`,
   if present, in a private directory. Keep these files even after import.
2. List every stored project path with its workspace UUID in a private JSON file.
   The format is an array of pairs, for example
   `[["/home/me/project", "206cb4b1-dcc1-42aa-850a-9cee98a90821"]]`.
   Use `[]` for a desk-only board.
3. Point a separate server config at a database path that does not exist. Run
   `tsk-sync import <config.toml> <frozen-tsk.json> <project-map.json>` before starting
   that authority or issuing tokens. The command never merges into an existing database.
4. Test the import and a backup restore on loopback. Use fresh client state directories,
   a fresh workspace UUID, and the same project UUIDs in each client's mapping.

The import keeps task IDs, numbers, and paper trails. Hard trash, local undo, and launch
records stay in the private local copy. The local terminal board does not become a shared
terminal board. Do not let local and shared clients write to separate copies after cutover.

## Restore rehearsal

1. Start `tsk-sync-backup.service` and pick the latest dated backup. Run
   `sqlite3 -readonly <backup> 'PRAGMA integrity_check;'` and expect `ok`.
2. Copy it into a separate private directory with a disposable config pointing at
   the copy and a free loopback port. Start `tsk-sync serve` with that config,
   compare `/health` and the authenticated snapshot, and stop the disposable instance.
3. For a real restore, stop both `tsk-sync-proxy.service` and `tsk-sync.service` first.
   Preserve the old database and its sidecars together. Install the verified snapshot
   as `authority.db` owned by `tsk-sync` with mode `0600`. Never carry old WAL or SHM
   files into the restored database. Start the authority, verify it, then start ingress.
