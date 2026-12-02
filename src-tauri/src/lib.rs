mod api;
mod download;
mod lines;
mod media;
mod net;
mod session;
mod ts2mp4;

use api::Api;
use download::DownloadManager;
use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(Api::new())
        .manage(DownloadManager::new())
        .setup(|app| {
            if let Ok(dir) = app.path().app_data_dir() {
                let _ = std::fs::create_dir_all(&dir);
                // 上次选择的线路（设置 → 线路）在启动时恢复
                net::bind_base(&dir);
                let state: tauri::State<Api> = app.state();
                state.session.bind(dir.clone());
                let dl: tauri::State<DownloadManager> = app.state();
                dl.bind(app.handle().clone(), dir);
            }
            Ok(())
        })
        .register_asynchronous_uri_scheme_protocol("hg", |ctx, request, responder| {
            let uri = request.uri().clone();
            let path = uri.path().to_string();
            let query = uri.query().unwrap_or("").to_string();
            let range = request
                .headers()
                .get("range")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let dl = ctx.app_handle().try_state::<DownloadManager>().map(|s| s.inner().clone());
            // 自定义协议基址随平台不同，统一定义在 media::LOCAL_ORIGIN
            // （Windows/Android 是 http://<scheme>.localhost，macOS/iOS/Linux 是 <scheme>://localhost）。
            // 它同时是 m3u8 分片/key 改写用的前缀，必须与前端 src/api.ts 的 LOCAL 一致。
            tauri::async_runtime::spawn(async move {
                let resp = media::handle_with_local(
                    &path,
                    &query,
                    media::LOCAL_ORIGIN,
                    range.as_deref(),
                    dl.as_ref(),
                )
                .await;
                responder.respond(resp);
            });
        })
        .invoke_handler(tauri::generate_handler![
            api::app_boot,
            api::debug_log,
            api::net_diag,
            api::line_state,
            api::line_set,
            api::line_mirrors,
            api::line_probe,
            api::check_update,
            api::open_url,
            api::api_login,
            api::api_register,
            api::api_logout,
            api::api_me,
            api::api_feed,
            api::api_category,
            api::api_rank,
            api::api_search,
            api::cache_clear,
            api::api_posts,
            api::api_post,
            api::api_post_like,
            api::api_post_collect,
            api::api_post_comments,
            api::api_video,
            api::api_play,
            api::api_comments,
            api::api_comment_send,
            api::api_like,
            api::api_collect,
            api::api_follow,
            download::dl_list,
            download::dl_config,
            download::dl_set_config,
            download::dl_enqueue,
            download::dl_pause,
            download::dl_resume,
            download::dl_pause_all,
            download::dl_resume_all,
            download::dl_remove,
            download::dl_clear_done,
            download::dl_mark_exported,
            download::dl_open_folder,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
