use std::sync::Arc;

use ksni::TrayMethods;

use crate::ipc::IpcCommand;

struct InternTray {
    send: Arc<dyn Fn(IpcCommand) + Send + Sync>,
}

impl ksni::Tray for InternTray {
    fn id(&self) -> String {
        "intern".to_string()
    }

    fn title(&self) -> String {
        "Intern".to_string()
    }

    fn icon_name(&self) -> String {
        "system-search-symbolic".to_string()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![bolt_icon_argb32()]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        (self.send)(IpcCommand::Toggle);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        vec![
            StandardItem {
                label: "Toggle Intern".to_string(),
                activate: Box::new(|tray: &mut Self| (tray.send)(IpcCommand::Toggle)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Settings…".to_string(),
                activate: Box::new(|tray: &mut Self| (tray.send)(IpcCommand::Settings)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit Intern".to_string(),
                activate: Box::new(|tray: &mut Self| (tray.send)(IpcCommand::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Spawn a StatusNotifierItem system tray icon on a background Tokio task.
/// Gracefully ignores errors if the compositor has no StatusNotifierWatcher.
pub fn spawn_tray(
    rt: &tokio::runtime::Handle,
    send: impl Fn(IpcCommand) + Send + Sync + 'static,
) {
    let tray = InternTray {
        send: Arc::new(send),
    };
    rt.spawn(async move {
        let _handle = tray.spawn().await;
        // Keep the handle alive for the lifetime of the daemon.
        std::future::pending::<()>().await;
    });
}

fn bolt_icon_argb32() -> ksni::Icon {
    // Render a crisp 24x24 white lightning bolt into ARGB32 (network byte order) using tiny-skia.
    let size = 24u32;
    let mut pixmap = tiny_skia::Pixmap::new(size, size).expect("pixmap");
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(13.5, 2.0);
    pb.line_to(5.5, 13.0);
    pb.line_to(11.5, 13.0);
    pb.line_to(10.5, 22.0);
    pb.line_to(18.5, 11.0);
    pb.line_to(12.5, 11.0);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(240, 242, 248, 255);
        paint.anti_alias = true;
        pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    let mut argb = Vec::with_capacity((size * size * 4) as usize);
    for px in pixmap.pixels() {
        let a = px.alpha();
        let (r, g, b) = if a > 0 {
            (
                ((px.red() as u16 * 255) / a as u16).min(255) as u8,
                ((px.green() as u16 * 255) / a as u16).min(255) as u8,
                ((px.blue() as u16 * 255) / a as u16).min(255) as u8,
            )
        } else {
            (0, 0, 0)
        };
        argb.push(a);
        argb.push(r);
        argb.push(g);
        argb.push(b);
    }
    ksni::Icon {
        width: size as i32,
        height: size as i32,
        data: argb,
    }
}
