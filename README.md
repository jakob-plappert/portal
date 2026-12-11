# Portal

Portal is a native, local-first desktop workspace built with Rust and Slint.
Nexus Studio brings storyboards, reusable assets, FLUX 3.1 image and video
generation, prompt-based edits, and local MP4 export into one workspace.
Home organizes projects and shots.

## Run locally

```bash
cd portal-app
cargo run
```

Runtime data is written under `portaldata/` by default and is not committed.

## Nexus Studio

1. Configure a Black Forest Labs and an OpenAI key in **Settings → Studio
   APIs**, or set `BFL_API_KEY` and `OPENAI_API_KEY` before launching Portal.
2. In **Nexus Studio**, import assets, write a brief, and choose **Plan with
   OpenAI**. Review the proposed scenes and edit their prompts and references.
3. Choose **Render with FLUX** to create a still, video or edit. Completed
   takes appear in Assets.
4. To assemble a video, put FFmpeg and ffprobe on PATH, add video assets in
   **Cut**, set their order and trim times, and choose **Export MP4**.

## Start here

- [Portal context](PORTAL_CONTEXT.md) — canonical product and architecture orientation
- [Contributor instructions](AGENTS.md) — repository working rules
- [Internal app development guide](docs/APP_DEVELOPMENT_GUIDE.md) — how to add a built-in app
- [Nexus and RunPod](docs/runpod-nexus.md) — provider setup, worker, cost, and failure behavior
