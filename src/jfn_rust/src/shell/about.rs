//! The about panel.

use std::path::{Path, PathBuf};

use iced_core::text::{IntoFragment, Wrapping};
use iced_core::widget::Id;
use iced_core::{Alignment, Element, Length, Padding};
use iced_widget::{Text, Widget as _, button, column, container, image, row, text};
use jfn_platform_abi::PlatformLease;

use crate::shell::controls;
use crate::shell::theme::{self, Theme};

pub const CONFIG_DIRECTORY_CONTROL: Id = Id::new("shell-about-config-directory");
pub const CURRENT_LOG_CONTROL: Id = Id::new("shell-about-current-log");

const VERSION_LABEL: &str = "Version";
const CEF_LABEL: &str = "CEF";

#[derive(Clone, Debug)]
pub enum Message {
    OpenPath(PathBuf),
}

pub struct About {
    metadata: crate::shell::metadata::ApplicationMetadata,
    platform: PlatformLease,
}

impl About {
    /// Rows: app version, CEF version, config directory, current log file.
    /// The two path rows are absolute and clickable.
    #[must_use]
    pub const fn new(
        metadata: crate::shell::metadata::ApplicationMetadata,
        platform: PlatformLease,
    ) -> Self {
        Self { metadata, platform }
    }

    #[must_use]
    pub fn view(&self) -> Element<'_, Message, Theme, iced_wgpu::Renderer> {
        let mut rows = column![
            Self::row(VERSION_LABEL, &self.metadata.app_version, None),
            Self::row(CEF_LABEL, &self.metadata.cef_version, None),
        ]
        .spacing(8);
        for (label, id, path) in self.path_actions() {
            rows = rows.push(Self::row(
                label,
                &path.to_string_lossy(),
                Some((id, path.clone())),
            ));
        }

        about_layout(
            image(crate::shell::logo::handle())
                .width(Length::Fixed(crate::shell::logo::ABOUT_WIDTH)),
            rows,
        )
    }

    fn path_actions(&self) -> Vec<(&'static str, Id, &PathBuf)> {
        let mut actions = vec![(
            "Config directory",
            CONFIG_DIRECTORY_CONTROL,
            &self.metadata.config_dir,
        )];
        if let Some(log) = &self.metadata.log_file {
            actions.push(("Current log file", CURRENT_LOG_CONTROL, log));
        }
        actions
    }

    fn row<'a>(
        label: &'a str,
        value: &str,
        action: Option<(Id, PathBuf)>,
    ) -> Element<'a, Message, Theme, iced_wgpu::Renderer> {
        let value = value.to_owned();
        let value: Element<'a, Message, Theme, iced_wgpu::Renderer> = match action {
            Some((id, path)) => {
                let message = Message::OpenPath(path);
                controls::action(
                    id,
                    button(wrapped(value).class(Some(theme::LINK)))
                        .on_press(message.clone())
                        .class(theme::ButtonClass::Chrome)
                        .padding(0),
                    message,
                )
            }
            None => wrapped(value).boxed(),
        };
        metadata_row(wrapped(label).class(Some(theme::MUTED)), value)
    }

    /// Opens the row's path through `Platform::open_path`.
    pub fn open(&self, path: &Path) {
        if let Err(error) = self.platform.platform().open_path(path) {
            self.platform.failed(error);
        }
    }
}

fn about_layout<'a, Message: 'a, Renderer: iced_core::Renderer + 'a>(
    logo: impl iced_core::Widget<Message, Theme, Renderer> + 'a,
    rows: impl iced_core::Widget<Message, Theme, Renderer> + 'a,
) -> Element<'a, Message, Theme, Renderer> {
    column![container(logo).padding(Padding::from([8, 0])), rows]
        .spacing(16)
        .width(Length::Fill)
        .align_x(Alignment::Center)
        .boxed()
}

fn metadata_row<'a, Message: 'a, Renderer: iced_core::Renderer + 'a>(
    label: impl iced_core::Widget<Message, Theme, Renderer> + 'a,
    value: impl iced_core::Widget<Message, Theme, Renderer> + 'a,
) -> Element<'a, Message, Theme, Renderer> {
    row![
        container(label).width(Length::Fixed(140.0)),
        container(value).width(Length::Fill),
    ]
    .width(Length::Fill)
    .boxed()
}

/// Panel text that wraps on a word where it can and inside a token where it
/// cannot: a path is one unbreakable word, and word wrapping alone paints it
/// past the width its column was given.
fn wrapped<'a>(content: impl IntoFragment<'a>) -> Text<'a, Theme> {
    text(content).wrapping(Wrapping::WordOrGlyph)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn about(log_file: Option<PathBuf>) -> About {
        About::new(
            crate::shell::metadata::ApplicationMetadata {
                log_file,
                ..crate::shell::metadata::ApplicationMetadata::testing()
            },
            crate::fake_platform::lease(crate::fake_platform::gpu()),
        )
    }

    #[test]
    fn version_labels_are_exact() {
        assert_eq!([VERSION_LABEL, CEF_LABEL], ["Version", "CEF"]);
    }

    #[test]
    fn about_layout_fills_rows_and_centers_the_logo() {
        use iced_core::layout::Limits;
        use iced_core::widget::Tree;
        use iced_core::{Layout, Widget as _};
        use iced_widget::Space;

        let rows = iced_widget::column![
            metadata_row(Space::new(), Space::new()),
            metadata_row(Space::new(), Space::new()),
        ];
        let mut content: Element<'_, (), Theme, ()> = about_layout(
            Space::new()
                .width(Length::Fixed(crate::shell::logo::ABOUT_WIDTH))
                .height(Length::Fixed(1.0)),
            rows,
        );
        let mut tree = Tree::new(&content);
        tree.diff(&mut content);
        let parent = iced_core::Size::new(632.0, 400.0);
        content.layout(&mut tree, &(), &Limits::new(iced_core::Size::ZERO, parent));
        let root = Layout::new(tree.size);
        let mut children = root.iter(&tree.children);
        let (logo, _) = children.next().expect("logo");
        let logo = logo.bounds();
        let (rows, rows_tree) = children.next().expect("rows");
        let (first_row, first_row_tree) = rows.iter(&rows_tree.children).next().expect("first row");
        let mut row_children = first_row.iter(&first_row_tree.children);
        let (label, _) = row_children.next().expect("label");
        let (value, _) = row_children.next().expect("value");
        let value = value.bounds();

        assert_eq!(root.bounds().width, parent.width);
        assert_eq!(rows.bounds().width, parent.width);
        assert_eq!(first_row.bounds().width, parent.width);
        assert_eq!(label.bounds().width, 140.0);
        assert_eq!(value.x, 140.0);
        assert_eq!(value.x + value.width, first_row.bounds().width);
        assert_eq!(
            logo.x,
            (parent.width - crate::shell::logo::ABOUT_WIDTH) / 2.0
        );
    }

    #[test]
    fn rendered_actions_expose_config_directory_first_without_a_log() {
        let about = about(None);

        assert_eq!(
            about
                .path_actions()
                .into_iter()
                .map(|(_, id, _)| id)
                .collect::<Vec<_>>(),
            [CONFIG_DIRECTORY_CONTROL]
        );
    }

    #[test]
    fn rendered_actions_expose_config_then_current_log_in_visual_tab_order() {
        let about = about(Some(PathBuf::from("/current.log")));

        assert_eq!(
            about
                .path_actions()
                .into_iter()
                .map(|(_, id, _)| id)
                .collect::<Vec<_>>(),
            [CONFIG_DIRECTORY_CONTROL, CURRENT_LOG_CONTROL]
        );
    }
}
