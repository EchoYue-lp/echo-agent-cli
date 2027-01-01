//! 附加根只允许显式只读引用。按本次请求的授权列表构建，不复用历史中的目录。
use echo_agent::error::{ReactError, Result};
use echo_agent::tools::{
    Tool, ToolContext, ToolParameters, ToolResult, ToolRiskLevel,
    files::files::{ListDirTool, ReadFileTool},
    permission::ToolPermission,
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::path::PathBuf;

pub struct ReferenceDirectories(pub Vec<PathBuf>);
impl Tool for ReferenceDirectories {
    fn name(&self) -> &str {
        "reference_directory"
    }
    fn description(&self) -> &str {
        "Read a file or list entries in a read-only additional workspace root. Choose a root from the allowed list and supply a relative path."
    }
    fn permissions(&self) -> Vec<ToolPermission> {
        vec![ToolPermission::Read]
    }
    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::ReadOnly
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","additionalProperties":false,"required":["root","operation","path"],
        "properties":{
            "root":{"type":"string","enum":self.0},"operation":{"type":"string","enum":["read","list"]},
            "path":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":200}
        }})
    }
    fn execute_with_context<'a>(
        &'a self,
        mut params: ToolParameters,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            let denied = || ReactError::Other("invalid reference directory request".into());
            let requested = params.remove("root").ok_or_else(denied)?;
            let name = requested.as_str().ok_or_else(denied)?;
            let root = self
                .0
                .iter()
                .find(|root| root.to_str() == Some(name))
                .ok_or_else(denied)?;
            let op = params.remove("operation").ok_or_else(denied)?;
            let path = params
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(denied)?;
            if std::path::Path::new(path).is_absolute() || path.is_empty() {
                return Err(denied());
            }
            match op.as_str() {
                Some("read") => {
                    ReadFileTool::with_base_dir(root)
                        .execute_with_context(params, ctx)
                        .await
                }
                Some("list") => {
                    ListDirTool::with_base_dir(root)
                        .execute_with_context(params, ctx)
                        .await
                }
                _ => Err(denied()),
            }
        })
    }
}
