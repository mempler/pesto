//! Only send progress messages to clients that negotiated workDoneProgress.

use lsp_types::NumberOrString;
use lsp_types::ProgressParams;
use lsp_types::ProgressParamsValue;
use lsp_types::WorkDoneProgress;
use lsp_types::WorkDoneProgressBegin;
use lsp_types::WorkDoneProgressCreateParams;
use lsp_types::WorkDoneProgressEnd;
use lsp_types::notification::Progress;
use lsp_types::request::WorkDoneProgressCreate;

use super::Server;

impl Server {
    pub(super) fn begin_progress(&mut self, token: &str, title: String) {
        if !self.config.client.work_done_progress {
            return;
        }
        let token = NumberOrString::String(token.into());
        self.send_request::<WorkDoneProgressCreate>(WorkDoneProgressCreateParams {
            token: token.clone(),
        });
        self.send_notification::<Progress>(ProgressParams {
            token,
            value: ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(WorkDoneProgressBegin {
                title,
                ..Default::default()
            })),
        });
    }

    pub(super) fn end_progress(&mut self, token: &str, message: Option<&str>) {
        if !self.config.client.work_done_progress {
            return;
        }
        self.send_notification::<Progress>(ProgressParams {
            token: NumberOrString::String(token.into()),
            value: ProgressParamsValue::WorkDone(WorkDoneProgress::End(WorkDoneProgressEnd {
                message: message.map(String::from),
            })),
        });
    }
}
