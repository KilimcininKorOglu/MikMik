use crate::util::ValueExt;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{Refusal, MALFORMED};

pub const FILE_REFERENCES_LEAD: &str = "FILE REFERENCES (from the app you are running in, not from the connector):";
pub const ORG_CONNECTOR: &str = "org_connector";
pub const NO_REFERENCE_TOOLS: [&str; 6] = ["copy_file", "create_filter", "share_file", "update_file", "sharepoint_copy_item", "sharepoint_move_item"];
pub const UPLOAD_TOKEN_HEADER: &str = "x-upload-token";
pub const OWN_PUT_HEADERS: [&str; 2] = [UPLOAD_TOKEN_HEADER, "content-type"];
pub const TARGET_REFUSED_LOG: &str = "[file inputs] a file was not sent: the upload target in the connector's answer was refused, because ";
pub const SERVICE_HOST_SHA256: &str = "10160bc565715622836566a1f58ccbdda18e558b444bf8fd048183b989b8fdfc";
pub const MAX_ANSWER_BYTES: usize = 4096;
pub const PUT_TIMEOUT_MS: u64 = 120_000;
pub const PUT_STALL_LIMIT_MS: u64 = 1_020_000;
pub const MAX_HEADER_TEXT: usize = 4096;
pub const MAX_ERROR_BODY: usize = 65_536;
pub const MAX_CONNECTOR_FILE: u64 = 523_239_424;
pub const MAX_ODD_BLANKS: usize = 7;
pub const PERSON_SHOWN: [&str; 8] = [
    "put_busy",
    "put_feature_off",
    "put_login_refused",
    "put_network_not_allowed",
    "put_no_login",
    "put_org_not_allowed",
    "put_service_fault",
    "put_tool_policy_not_allowed",
];

pub const POLICY_DENIED: &str = "an organization policy doesn't allow sending files to claude.ai connectors.";
pub const POLICY_UNREAD: &str = "Claude Code could not confirm whether this account may send files to claude.ai connectors.";
pub const INTERRUPTED: &str = "Sending files was interrupted.";
pub const SIGNED_IN_ELSEWHERE: &str = "Claude Code's sign-in does not match the Claude account and organization the user was asked about";
pub const SIGN_IN_UNCONFIRMED: &str = "Claude Code could not confirm that the Claude account is still the one that was signed in when the user was asked";
pub const NOT_IN_THIS_SESSION: &str = "sending files to connectors is not available in this session";
pub const NOT_SENT_UNLESS_ALLOWED: &str = "No file is sent unless this call is allowed.";

static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{43}$").expect("token pattern"));
static HEADER_VALUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[!-~](?:[\t -~]*[!-~])?$").expect("header value pattern"));
static ORIGIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*://[A-Za-z0-9.-]+(?::[1-9][0-9]*)?$").expect("origin pattern"));
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^sha256:([0-9a-f]{64}):(/.*)$").expect("reference pattern"));

pub fn token_shaped(token: &str) -> bool {
    TOKEN.is_match(token)
}

pub fn header_value_ok(value: &str) -> bool {
    HEADER_VALUE.is_match(value)
}

pub fn origin_shaped(origin: &str) -> bool {
    ORIGIN.is_match(origin)
}

pub fn parse_reference(text: &str) -> Option<(&str, &str)> {
    let caps = REFERENCE.captures(text)?;
    Some((caps.get(1)?.as_str(), caps.get(2)?.as_str()))
}

const REFERENCE_TOOLS_JSON: &str = r##"[{"connectorOrigin":"https://drivemcp.googleapis.com","connectorPath":"/mcp/v1","desktopMark":"googleDriveFill","desktopHostFillMark":"googleDriveHostFill","toolName":"create_file","argument":"base64Content","wrongArguments":["content"],"textArgument":"textContent","flag":"tengu_clever_bonbon","orgConnector":{"name":"org-connector-google_drive","flag":"tengu_pebble_brook"},"policy":"allow_drive_file_references","serviceName":"Google Drive","referenceEffect":"uploads the content of the local file it names to Google Drive","descriptionHint":"FILE REFERENCES: to upload a file you can read here, don't type its base64; set base64Content to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to upload a local file with Google Drive's create_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set base64Content to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. This works only in that Google Drive tool: other connectors can't read a file reference. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to upload a local file with create_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set base64Content to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. If a reference is refused, do what the refusal says.","uploadEvent":"tengu_mcp_drive_file_reference_upload","featureName":"mcp_drive_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB"},{"connectorOrigin":"https://gmailmcp.googleapis.com","connectorPath":"/mcp/v1","argument":"attachments","entryKey":"content","wrongArguments":[],"flag":"tengu_snug_pine","orgConnector":{"name":"org-connector-gmail","flag":"tengu_pebble_brook"},"serviceName":"Gmail","policy":"allow_gmail_file_references","referenceEffect":"attaches the content of the local file it names to this Gmail email or draft, for the call's recipients","uploadEvent":"tengu_mcp_gmail_file_reference_upload","featureName":"mcp_gmail_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","maxTotalBytes":24117248,"maxTotalText":"23 MB","maxAttachments":10,"proxyFills":{"toolName":"send_message","descriptionIncludes":"ATTACHMENTS: to attach a file from this session"},"toolName":"create_draft","descriptionHint":"FILE REFERENCES: to attach a file you can read here, don't type its base64; set the attachment's content to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>, and set filename to the file's name. The app fills in the file's content when the call runs. An update_draft call removes a draft's files, so to change a draft that has files, make a new draft with the same files.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to attach a local file in Gmail's create_draft or send_message, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set the attachment's content to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>, and set filename to the file's name. The app fills in the file's content when the call runs. This works only in those two Gmail tools: other connectors can't read a file reference. An update_draft call removes a draft's files, so to change a draft that has files, make a new draft with the same files. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to attach a local file in a create_draft or send_message call, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set the attachment's content to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>, and set filename to the file's name. The app fills in the file's content when the call runs. An update_draft call removes a draft's files, so to change a draft that has files, make a new draft with the same files. If a reference is refused, do what the refusal says.","recipientCheck":"draft"},{"connectorOrigin":"https://gmailmcp.googleapis.com","connectorPath":"/mcp/v1","argument":"attachments","entryKey":"content","wrongArguments":[],"flag":"tengu_snug_pine","orgConnector":{"name":"org-connector-gmail","flag":"tengu_pebble_brook"},"serviceName":"Gmail","policy":"allow_gmail_file_references","referenceEffect":"attaches the content of the local file it names to this Gmail email or draft, for the call's recipients","uploadEvent":"tengu_mcp_gmail_file_reference_upload","featureName":"mcp_gmail_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","maxTotalBytes":24117248,"maxTotalText":"23 MB","maxAttachments":10,"proxyFills":{"toolName":"send_message","descriptionIncludes":"ATTACHMENTS: to attach a file from this session"},"toolName":"update_draft","recipientCheck":"never"},{"connectorOrigin":"https://gmailmcp.googleapis.com","connectorPath":"/mcp/v1","argument":"attachments","entryKey":"content","wrongArguments":[],"flag":"tengu_snug_pine","orgConnector":{"name":"org-connector-gmail","flag":"tengu_pebble_brook"},"serviceName":"Gmail","policy":"allow_gmail_file_references","referenceEffect":"attaches the content of the local file it names to this Gmail email or draft, for the call's recipients","uploadEvent":"tengu_mcp_gmail_file_reference_upload","featureName":"mcp_gmail_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","maxTotalBytes":24117248,"maxTotalText":"23 MB","maxAttachments":10,"proxyFills":{"toolName":"send_message","descriptionIncludes":"ATTACHMENTS: to attach a file from this session"},"toolName":"send_message","descriptionHint":"FILE REFERENCES: to attach a file you can read here, don't type its base64; set the attachment's content to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>, and set filename to the file's name. The app fills in the file's content when the call runs. An update_draft call removes a draft's files, so to change a draft that has files, make a new draft with the same files.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to attach a local file in Gmail's create_draft or send_message, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set the attachment's content to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>, and set filename to the file's name. The app fills in the file's content when the call runs. This works only in those two Gmail tools: other connectors can't read a file reference. An update_draft call removes a draft's files, so to change a draft that has files, make a new draft with the same files. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to attach a local file in a create_draft or send_message call, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set the attachment's content to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>, and set filename to the file's name. The app fills in the file's content when the call runs. An update_draft call removes a draft's files, so to change a draft that has files, make a new draft with the same files. If a reference is refused, do what the refusal says.","recipientCheck":"send"},{"connectorOrigin":"https://gmailmcp.googleapis.com","connectorPath":"/mcp/v1","argument":"attachments","entryKey":"content","wrongArguments":[],"flag":"tengu_snug_pine","orgConnector":{"name":"org-connector-gmail","flag":"tengu_pebble_brook"},"serviceName":"Gmail","policy":"allow_gmail_file_references","referenceEffect":"attaches the content of the local file it names to this Gmail email or draft, for the call's recipients","uploadEvent":"tengu_mcp_gmail_file_reference_upload","featureName":"mcp_gmail_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","maxTotalBytes":24117248,"maxTotalText":"23 MB","maxAttachments":10,"proxyFills":{"toolName":"send_message","descriptionIncludes":"ATTACHMENTS: to attach a file from this session"},"toolName":"reply","recipientCheck":"other_tool"},{"connectorOrigin":"https://gmailmcp.googleapis.com","connectorPath":"/mcp/v1","argument":"attachments","entryKey":"content","wrongArguments":[],"flag":"tengu_snug_pine","orgConnector":{"name":"org-connector-gmail","flag":"tengu_pebble_brook"},"serviceName":"Gmail","policy":"allow_gmail_file_references","referenceEffect":"attaches the content of the local file it names to this Gmail email or draft, for the call's recipients","uploadEvent":"tengu_mcp_gmail_file_reference_upload","featureName":"mcp_gmail_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","maxTotalBytes":24117248,"maxTotalText":"23 MB","maxAttachments":10,"proxyFills":{"toolName":"send_message","descriptionIncludes":"ATTACHMENTS: to attach a file from this session"},"toolName":"forward","recipientCheck":"other_tool"},{"argument":"contentBase64","wrongArguments":["content"],"wrongArgumentsHoldText":true,"textArgument":"content","flag":"tengu_curried_forest","policy":"allow_m365_file_references","serviceName":"Microsoft 365","referenceEffect":"saves the content of the local file it names to SharePoint or OneDrive","descriptionHint":"FILE REFERENCES: to save a file you can read here, don't type its base64; set contentBase64 to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. This works only in sharepoint_upload_file and sharepoint_update_file: other connectors can't read a file reference. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. If a reference is refused, do what the refusal says.","uploadEvent":"tengu_mcp_m365_file_reference_upload","featureName":"mcp_m365_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","connectorOrigin":"https://microsoft365.mcp.claude.com","connectorPath":"/mcp","toolName":"sharepoint_upload_file"},{"argument":"contentBase64","wrongArguments":["content"],"wrongArgumentsHoldText":true,"textArgument":"content","flag":"tengu_curried_forest","policy":"allow_m365_file_references","serviceName":"Microsoft 365","referenceEffect":"saves the content of the local file it names to SharePoint or OneDrive","descriptionHint":"FILE REFERENCES: to save a file you can read here, don't type its base64; set contentBase64 to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. This works only in sharepoint_upload_file and sharepoint_update_file: other connectors can't read a file reference. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. If a reference is refused, do what the refusal says.","uploadEvent":"tengu_mcp_m365_file_reference_upload","featureName":"mcp_m365_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","connectorOrigin":"https://microsoft365.mcp.claude.com","connectorPath":"/mcp","toolName":"sharepoint_update_file"},{"argument":"contentBase64","wrongArguments":["content"],"wrongArgumentsHoldText":true,"textArgument":"content","flag":"tengu_curried_forest","policy":"allow_m365_file_references","serviceName":"Microsoft 365","referenceEffect":"saves the content of the local file it names to SharePoint or OneDrive","descriptionHint":"FILE REFERENCES: to save a file you can read here, don't type its base64; set contentBase64 to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. This works only in sharepoint_upload_file and sharepoint_update_file: other connectors can't read a file reference. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. If a reference is refused, do what the refusal says.","uploadEvent":"tengu_mcp_m365_file_reference_upload","featureName":"mcp_m365_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","connectorOrigin":"https://microsoft365.mcp.claude.com","connectorPath":"","toolName":"sharepoint_upload_file"},{"argument":"contentBase64","wrongArguments":["content"],"wrongArgumentsHoldText":true,"textArgument":"content","flag":"tengu_curried_forest","policy":"allow_m365_file_references","serviceName":"Microsoft 365","referenceEffect":"saves the content of the local file it names to SharePoint or OneDrive","descriptionHint":"FILE REFERENCES: to save a file you can read here, don't type its base64; set contentBase64 to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. This works only in sharepoint_upload_file and sharepoint_update_file: other connectors can't read a file reference. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. If a reference is refused, do what the refusal says.","uploadEvent":"tengu_mcp_m365_file_reference_upload","featureName":"mcp_m365_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","connectorOrigin":"https://microsoft365.mcp.claude.com","connectorPath":"","toolName":"sharepoint_update_file"},{"argument":"contentBase64","wrongArguments":["content"],"wrongArgumentsHoldText":true,"textArgument":"content","flag":"tengu_curried_forest","policy":"allow_m365_file_references","serviceName":"Microsoft 365","referenceEffect":"saves the content of the local file it names to SharePoint or OneDrive","descriptionHint":"FILE REFERENCES: to save a file you can read here, don't type its base64; set contentBase64 to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. This works only in sharepoint_upload_file and sharepoint_update_file: other connectors can't read a file reference. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. If a reference is refused, do what the refusal says.","uploadEvent":"tengu_mcp_m365_file_reference_upload","featureName":"mcp_m365_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","connectorOrigin":"https://microsoft365.mcp.claude.com","connectorPath":"/mcp/v1","toolName":"sharepoint_upload_file"},{"argument":"contentBase64","wrongArguments":["content"],"wrongArgumentsHoldText":true,"textArgument":"content","flag":"tengu_curried_forest","policy":"allow_m365_file_references","serviceName":"Microsoft 365","referenceEffect":"saves the content of the local file it names to SharePoint or OneDrive","descriptionHint":"FILE REFERENCES: to save a file you can read here, don't type its base64; set contentBase64 to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. This works only in sharepoint_upload_file and sharepoint_update_file: other connectors can't read a file reference. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. If a reference is refused, do what the refusal says.","uploadEvent":"tengu_mcp_m365_file_reference_upload","featureName":"mcp_m365_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","connectorOrigin":"https://microsoft365.mcp.claude.com","connectorPath":"/mcp/v1","toolName":"sharepoint_update_file"},{"argument":"contentBase64","wrongArguments":["content"],"wrongArgumentsHoldText":true,"textArgument":"content","flag":"tengu_curried_forest","policy":"allow_m365_file_references","serviceName":"Microsoft 365","referenceEffect":"saves the content of the local file it names to SharePoint or OneDrive","descriptionHint":"FILE REFERENCES: to save a file you can read here, don't type its base64; set contentBase64 to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. This works only in sharepoint_upload_file and sharepoint_update_file: other connectors can't read a file reference. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. If a reference is refused, do what the refusal says.","uploadEvent":"tengu_mcp_m365_file_reference_upload","featureName":"mcp_m365_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","connectorOrigin":"https://microsoft365.mcp.claude.com","connectorPath":"/personal/mcp","toolName":"sharepoint_upload_file"},{"argument":"contentBase64","wrongArguments":["content"],"wrongArgumentsHoldText":true,"textArgument":"content","flag":"tengu_curried_forest","policy":"allow_m365_file_references","serviceName":"Microsoft 365","referenceEffect":"saves the content of the local file it names to SharePoint or OneDrive","descriptionHint":"FILE REFERENCES: to save a file you can read here, don't type its base64; set contentBase64 to a file reference, sha256:<64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit.","referenceNote":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. This works only in sharepoint_upload_file and sharepoint_update_file: other connectors can't read a file reference. If a reference is refused, do what the refusal says.","referenceNoteFlagOff":"FILE REFERENCES (from the app you are running in, not from the connector): to save a local file with sharepoint_upload_file or sharepoint_update_file, don't type its base64, even if the tool's description or earlier calls in this conversation show base64. Set contentBase64 to a file reference, sha256:<the file's SHA-256, as 64 lowercase hex>:<its absolute path, with / between folders>. The app fills in the file's content when the call runs. A file sent this way can be up to 10 MB (about 7 MB in some cloud sessions), whatever smaller size limit this tool states, so don't decline a file for that limit. If a reference is refused, do what the refusal says.","uploadEvent":"tengu_mcp_m365_file_reference_upload","featureName":"mcp_m365_file_reference","maxFileBytes":10485760,"maxFileText":"10 MB","connectorOrigin":"https://microsoft365.mcp.claude.com","connectorPath":"/personal/mcp","toolName":"sharepoint_update_file"}]"##;

static REFERENCE_TOOLS: LazyLock<Vec<Value>> =
    LazyLock::new(|| serde_json::from_str(REFERENCE_TOOLS_JSON).expect("reference tools table"));

pub fn reference_tool(origin: &str, path: &str, tool: &str) -> Option<&'static Value> {
    REFERENCE_TOOLS.iter().find(|entry| {
        entry["connectorOrigin"].as_str() == Some(origin) && entry["connectorPath"].as_str() == Some(path) && entry["toolName"].as_str() == Some(tool)
    })
}

pub fn reference_tools() -> &'static [Value] {
    &REFERENCE_TOOLS
}

pub fn person_text(key: &str) -> Option<&'static str> {
    Some(match key {
        "changed" => "The file changed after Claude Code read it. Ask Claude to send it again.",
        "put_busy" => "The upload service was busy. Try again in a moment.",
        "put_feature_off" => "Sending files to connectors isn't available for your account or organization.",
        "put_incomplete" => "The upload service didn't receive the whole file. Try again.",
        "put_login_refused" => "Your sign-in wasn't accepted. Run /login, then try again.",
        "put_network" => "The connection was lost. Try again.",
        "put_network_not_allowed" => "Your organization doesn't allow access to Claude from this network. Connect from an allowed network, then ask Claude to send it again.",
        "put_no_login" => "Sending files to a connector needs a claude.ai sign-in. Run /login, then try again.",
        "put_org_not_allowed" => "Your organization's settings don't allow sending files to connectors. An admin can change this.",
        "put_service_fault" => "The upload service had a problem. Try again later.",
        "put_storage_failed" => "The connector's storage didn't take the whole file. Part of the file may be there: check the connector before sending it again.",
        "put_too_slow" => "The connection was too slow for the file to arrive in time. Try again on a faster connection.",
        "put_tool_policy_not_allowed" => "Your organization's settings or your role may not allow sending this file, or they couldn't be checked. Ask an admin. If they allow sending the file, try again later.",
        _ => return None,
    })
}

pub fn service_code(key: &str) -> Option<&'static str> {
    Some(match key {
        "uploads_not_available" => "put_not_available_for_request",
        "tool_blocked" => "put_not_available_for_request",
        "connector_not_found" => "put_connector_not_allowed",
        "connector_not_listed" => "put_connector_not_allowed",
        "connector_not_eligible" => "put_connector_not_allowed",
        "connector_locked" => "put_connector_not_allowed",
        "connector_not_visible" => "put_connector_not_allowed",
        "connector_not_verified" => "put_connector_not_verified",
        "target_host_not_listed" => "put_target_refused",
        "target_not_allowed" => "put_target_refused",
        "bad_request" => "put_request_refused",
        "length_required" => "put_request_refused",
        "caller_not_allowed" => "put_request_refused",
        "size_mismatch" => "put_size_mismatch",
        "hash_mismatch" => "put_hash_mismatch",
        "body_incomplete" => "put_incomplete",
        "upload_too_slow" => "put_too_slow",
        "upload_not_found" => "put_not_found",
        "upload_in_progress" => "put_outcome_unknown",
        "record_unreadable" => "put_refused",
        "busy" => "put_busy",
        "send_failed" => "put_storage_failed",
        _ => return None,
    })
}

pub fn account_code(key: &str) -> Option<&'static str> {
    Some(match key {
        "oauth_scope_insufficient" => "put_account_not_allowed",
        "organization_banned" => "put_account_not_allowed",
        "hybrid_org_surface_unavailable" => "put_account_not_allowed",
        "ip_not_in_allowed_range" => "put_network_not_allowed",
        _ => return None,
    })
}

pub fn service_reason(code: &str, reason: Option<&str>) -> Option<&'static str> {
    Some(match (code, reason) {
        ("uploads_not_available", None) => "put_feature_off",
        ("uploads_not_available", Some("organization_setting")) => "put_org_not_allowed",
        ("uploads_not_available", Some("region")) => "put_region_not_allowed",
        ("uploads_not_available", Some("ip_allowlist")) => "put_ip_allowlist_not_allowed",
        ("uploads_not_available", Some("admin_limits")) => "put_admin_limits_not_allowed",
        ("uploads_not_available", Some("cloud_session")) => "put_cloud_session_not_allowed",
        ("uploads_not_available", Some("bound_credential")) => "put_bound_sign_in_not_allowed",
        ("uploads_not_available", Some("sign_in_not_accepted")) => "put_sign_in_not_accepted",
        ("uploads_not_available", Some("sealed_connector_address")) => "put_sealed_connector_not_allowed",
        ("tool_blocked", None) => "put_connector_not_allowed",
        ("tool_blocked", Some("organization_settings")) => "put_tool_policy_not_allowed",
        ("tool_blocked", Some("by_anthropic")) => "put_blocked_by_anthropic",
        ("unavailable", Some("connector_changed")) => "put_connector_changed",
        ("unavailable", Some("listing_changed")) => "put_connector_changed",
        ("unavailable", Some("link_ran_out")) => "put_link_ran_out",
        ("unavailable", Some("send_log_not_confirmed")) => "put_try_later",
        ("target_not_allowed", Some("file_digest_missing")) => "put_refused",
        ("target_not_allowed", Some("target_expired")) => "put_target_expired",
        ("bad_request", Some("client_address_missing")) => "put_refused",
        ("send_failed", Some("storage_address_refused")) => "put_target_refused",
        ("send_failed", Some("connection_not_set_up")) => "put_storage_not_connected",
        ("send_failed", Some("storage_certificate_not_accepted")) => "put_storage_certificate_refused",
        ("send_failed", Some("request_build")) => "put_service_fault",
        ("send_failed", Some("spool_read")) => "put_service_fault_mid_send",
        ("send_failed", Some("spool_check")) => "put_service_fault_mid_send",
        ("send_failed", Some("service_fault")) => "put_service_fault",
        _ => return None,
    })
}

pub fn storage_status_text(status: u16) -> Option<(&'static str, &'static str)> {
    Some(match status {
        401 => ("The connector's storage refused the file (HTTP 401). Its maker can look into that.", "it refused the file with HTTP 401. Trying again will most likely end the same way; the connector's maker can look into that."),
        403 => ("The connector's storage refused the file (HTTP 403). Its maker can look into that.", "it refused the file with HTTP 403. Trying again will most likely end the same way; the connector's maker can look into that."),
        404 => ("The connector's storage refused the file (HTTP 404). Its maker can look into that.", "it refused the file with HTTP 404. Trying again will most likely end the same way; the connector's maker can look into that."),
        413 => ("The connector says that the file is too large for it.", "it answered HTTP 413, so the file is too large for it."),
        429 => ("The connector's storage is busy. Try again later.", "it answered HTTP 429, so it is too busy for now. Trying again later may work."),
        _ => return None,
    })
}

pub fn mime_for_extension(key: &str) -> Option<&'static str> {
    Some(match key {
        "bmp" => "image/bmp",
        "csv" => "text/csv",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "gif" => "image/gif",
        "gz" => "application/gzip",
        "heic" => "image/heic",
        "jpeg" => "image/jpeg",
        "jpg" => "image/jpeg",
        "json" => "application/json",
        "m4a" => "audio/mp4",
        "md" => "text/markdown",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odt" => "application/vnd.oasis.opendocument.text",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "rtf" => "application/rtf",
        "tif" => "image/tiff",
        "tiff" => "image/tiff",
        "tsv" => "text/tab-separated-values",
        "txt" => "text/plain",
        "wav" => "audio/wav",
        "webm" => "video/webm",
        "webp" => "image/webp",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "zip" => "application/zip",
        _ => return None,
    })
}

pub fn download_failure(key: &str) -> Option<&'static str> {
    Some(match key {
        "target_unreadable" => "the connector's download details for it are not valid",
        "no_file_type" => "the connector didn't say what type of file it is; the connector's owner needs to add a file type (mimeType) to the offer",
        "link_not_usable" => "the link or the headers it was offered with are not ones Claude Code may use; running the tool again is unlikely to help until the server's owner fixes this",
        "address_not_allowed" => "its link leads to an address that Claude Code may not download from (a private or local one, or one of Anthropic's own), or would go through a proxy, where Claude Code cannot check the address; running the tool again is unlikely to help",
        "redirect_not_followed" => "the server's storage answered with another address instead of the file, which Claude Code doesn't follow; running the tool again is unlikely to help until the server's owner fixes this",
        "not_the_relay_address" => "the connector did not offer it through Anthropic's download service, the only place Claude Code downloads from",
        "expired" => "the offer to download it had expired before it could be fetched; running the tool again gets a new one",
        "too_large" => "its stated size is over 5 GB, or 500 MB where a file comes in one piece, the most Claude Code downloads",
        "over_result_cap" => "Claude Code downloads at most 1,000 files from one tool result (10 in a cloud session), and this one was past that",
        "over_result_bytes" => "Claude Code downloads at most 50 GB from one tool result, or 5 GB where files come in one piece, smallest files first",
        "over_result_time" => "Claude Code starts no download more than an hour after a tool result's first; asking for fewer files at a time may work",
        "policy_not_asked" => "the organization's policy can't be checked in this session (it is never asked for, for example with a custom API address), so downloads are off",
        "policy_not_loaded" => "the organization's policy had not loaded yet; running the tool again in a moment may work",
        "org_policy" => "the organization's policy does not allow downloading files from connectors",
        "training_mark_off" => "Claude Code can't mark this session's requests to keep connector files out of model training (it is signed in through another app, or its requests don't go straight to Anthropic); running the tool again here won't help",
        "isolation_policy" => "the organization's policy keeps connector data out of conversations that can use web search or web fetch, and a saved file could later be read in such a conversation",
        "nowhere_to_save" => "this session doesn't keep files on disk, or was started with --restricted, so there's nowhere to save it; running the tool again won't help",
        "hosted_session" => "files from a claude.ai connector aren't downloaded in a session that runs in the cloud or on a runner, or that Remote Control started; running the tool again here won't help",
        "no_permission" => "files aren't downloaded for a tool call a plugin made itself, or for one that skipped Claude Code's permission check; running it again the same way won't help",
        "disk_nearly_full" => "saving it would leave this computer's disk nearly full; freeing space, then running the tool again, may help",
        "plan_mode" => "Claude Code saves no connector files while in plan mode; running the tool again after leaving plan mode may download them",
        "folder_not_usable" => "the connector-downloads folder is not a plain folder Claude Code can use (for example, it is a link or a file); the person can move it aside, then run the tool again",
        "aborted" => "the request was stopped",
        "address_used_or_gone" => "its one-time download token was no longer valid (already used, expired, or issued to someone else); running the tool again gets a new one",
        "link_expired" => "the connector's own link to it had expired; running the tool again may give a new one",
        "partner_failed" => "the connector's storage did not send the whole file; running the tool again is unlikely to help until the connector's owner fixes this",
        "storage_refused" => "the connector's storage refused to send it (its link may have expired, or access to the file may have been removed); running the tool again asks the connector for a new link, which may work",
        "storage_not_found" => "the connector's storage found no file at the link the connector gave; running the tool again asks the connector for a new link, which may work",
        "storage_redirected" => "the connector's storage answered with another address instead of the file, which Anthropic's download service doesn't follow; running the tool again is unlikely to help until the connector's owner fixes this",
        "storage_error" => "the connector's storage had an error or was too busy; running the tool again in a moment may work",
        "storage_unreachable" => "Anthropic's download service couldn't reach the connector's storage; running the tool again may work",
        "storage_without_ranges" => "the connector's storage can't send a file this large in parts, or doesn't mark its version; running the tool again won't help until the connector's owner changes this",
        "link_refused" => "Anthropic's download service won't download from the link the connector provided; running the tool again is unlikely to help",
        "partner_too_slow" => "the connector's storage was too slow to send it; running the tool again may work",
        "contents_mismatch" => "what arrived did not match what the connector said about the file (its size or checksum); running the tool again may work, and if not, the problem is with the connector",
        "changed_meanwhile" => "the file was changed while it was being downloaded; running the tool again may work",
        "type_mismatch" => "what arrived was not the type of file the connector said it was; running the tool again may work, and if not, the problem is with the connector",
        "web_page_not_file" => "the connector's storage sent a web page instead of the file (such as a sign-in page, if its link has expired or needs a sign-in); running the tool again asks the connector for a new link, which may work",
        "duckdb_database" => "its first bytes mark it as a DuckDB database, and opening one can run SQL that its author wrote, so Claude Code did not save it; running the tool again won't help, but the person can get it from the connector's own app or site if they trust whoever made it",
        "relay_too_large" => "it was larger than Anthropic's download service allows",
        "over_download_limit" => "it was over 5 GB, the most Claude Code downloads",
        "folder_tracked_by_git" => "the connector-downloads folder holds files that git tracks, so a saved file could be committed; the person can take those files out of git (git rm --cached on them, the .gitignore in that folder included), then run the tool again",
        "folder_is_repository" => "the connector-downloads folder is a git repository of its own, so a saved file could be committed there; the person can move it aside, then run the tool again",
        "repository_not_checkable" => "the repository around the connector-downloads folder is laid out in a way Claude Code doesn't check (for example, its .git is a link that leads nowhere, or to a git folder that doesn't name this folder as its work tree), so it can't tell whether git tracks files in connector-downloads and saved nothing there",
        "git_check_failed" => "Claude Code could not finish checking that a downloaded file could not be committed to git (git may be missing, the repository may be unreadable or owned by another user, or a check took longer than 10 seconds), so it saved nothing there",
        "downloads_not_available" => "downloading files from connectors isn't available for this account or its organization",
        "downloads_blocked_by_admin" => "the organization's admin has turned off downloading files from connectors",
        "connector_not_allowed" => "files can't be downloaded from this connector (for example, because it isn't listed in Anthropic's connector directory); running the tool again won't change that",
        "connector_locked" => "an admin of the organization has locked this connector; running the tool again won't help until an admin unlocks it",
        "connector_no_access" => "this account can't use this connector; running the tool again won't change that",
        "connector_changed" => "the connector's settings changed while the download was being prepared; running the tool again may work",
        "directory_changed" => "the connector's listing in Anthropic's connector directory changed while the download was being prepared; running the tool again in about ten minutes may work",
        "service_unavailable" => "Anthropic's download service had a temporary problem; running the tool again later may work",
        "service_fault" => "Anthropic's download service has a problem on its side; running the tool again won't help until it is fixed",
        "refused" => "Anthropic's download service refused it; running the tool again is unlikely to help",
        "sign_in_refused" => "Anthropic's download service did not accept the claude.ai sign-in; the person can run /login again, then run the tool again",
        "sign_in_not_accepted" => "Anthropic's download service did not accept this session's claude.ai sign-in; signing in again or running the tool again won't change that",
        "no_sign_in" => "downloads need a claude.ai sign-in and Claude Code has none; the person can run /login, then run the tool again",
        "no_usable_length" => "the file came without a usable length and the offer stated no size, so Claude Code couldn't check that all of it arrived; running the tool again may work",
        "compressed" => "the file came in a compressed form that can't be checked; running the tool again is unlikely to help",
        "app_sign_in" => "the desktop app could not get a sign-in to fetch it with; the person can sign out of Claude in the app and sign in again, then run the tool again",
        "app_refused" => "the desktop app did not fetch it (for example, because connector files were switched off in it, or it is signed in as someone else); running the tool again won't help until that changes",
        "not_allowed_here" => "this session does not send requests to Anthropic's services (it uses another model provider, or non-essential traffic is turned off)",
        "network_not_allowed" => "the organization allows access to Claude only from certain networks, and this request didn't come from one of them; running the tool again won't help until the person connects from an allowed network",
        "relay_busy" => "Anthropic's download service was busy; running the tool again later may work",
        "cut_off" => "the download was cut off before the whole file arrived; running the tool again may work",
        "ended_unchecked" => "the download ended just before the file's last part: the connection was lost, or the file did not match the checksum the connector gave; running the tool again helps only with the first",
        "could_not_save" => "it could not be saved where this session keeps files",
        "disk_full" => "this computer's disk is full, or the space allowed on it is used up; freeing space, then running the tool again, may help",
        "write_refused" => "this computer refused to write it (the downloads folder or its disk may be read-only, or belong to another user); the person can change that, then run the tool again",
        "could_not_name" => "all of it arrived, but Claude Code could not give it its saved name",
        "failed" => "Claude Code failed to download it; running the tool again later may work",
        "ran_out_of_time" => "the download did not finish in the time Claude Code allows for a file of its size (5 minutes for most); running the tool again works only on a faster connection",
        "saved_path_tracked" => "what git tracks changed during the save (for example, git came to track the saved file under a Windows short name such as CONNEC~1), so Claude Code removed it rather than leave a file that could be committed; running the tool again may work",
        "saved_path_already_tracked" => "git already tracks the path it was saved at, under another spelling (for example a Windows short name such as CONNEC~1), so Claude Code removed it rather than leave a file that could be committed; it can't be saved there until that path is out of git's index",
        "folder_not_kept_out_of_git" => "the connector-downloads folder has a .gitignore that doesn't ignore everything (an empty one can be left by an earlier save that stopped partway), so connector files aren't saved there; the person can remove that .gitignore, then run the tool again",
        "tool_failed" => "the tool reported an error, and a cloud session doesn't save a file that comes with one",
        "save_unknown" => "it isn't known whether the session service saved it; don't run the tool again only for this file",
        "over_save_time" => "the call's other files took the whole time that saves may take; asking for fewer files at a time may work",
        "downloads_off" => "downloads were switched off in Claude Code while the tool was running",
        _ => return None,
    })
}

pub fn download_failure_short(key: &str) -> Option<&'static str> {
    Some(match key {
        "network_not_allowed" => "your organization doesn't allow access to Claude from this network. Connect from an allowed network, then ask Claude to download it again",
        "save_unknown" => "no answer came from the session service, which may have saved it all the same",
        "over_result_cap" => "Claude Code downloads at most 1,000 files from one tool result (10 in a cloud session)",
        "repository_not_checkable" => "the repository around the connector-downloads folder is laid out in a way Claude Code can't check, so it can't tell whether git would commit the file, and it did not save it",
        "git_check_failed" => "Claude Code could not finish checking whether git could commit the file, so it did not save it",
        "saved_path_tracked" => "the files git tracks changed during the save, so Claude Code removed the file rather than leave one that could be committed",
        "folder_not_kept_out_of_git" => "the connector-downloads folder has a .gitignore that doesn't ignore everything, so connector files aren't saved there",
        _ => return None,
    })
}

pub fn undo_failure(key: &str) -> Option<(&'static str, &'static str)> {
    Some(match key {
        "saved_path_tracked" => ("what git tracks changed during the save (for example, git came to track the saved file under a Windows short name such as CONNEC~1), so Claude Code tried to remove it rather than leave a file that could be committed, but could not; running the tool again may work", "the files git tracks changed during the save, so Claude Code tried to remove the file rather than leave one that could be committed, but could not"),
        "repository_not_checkable" => ("the repository around the connector-downloads folder is laid out in a way Claude Code doesn't check (for example, its .git is a link that leads nowhere, or to a git folder that doesn't name this folder as its work tree), so it can't tell whether git tracks files in connector-downloads; Claude Code tried to remove the file it had saved there, but could not", "Claude Code can't check the repository around the connector-downloads folder, so it can't tell whether git would commit the file; it tried to remove the file, but could not"),
        "git_check_failed" => ("Claude Code could not finish checking that a downloaded file could not be committed to git (git may be missing, the repository may be unreadable or owned by another user, or a check took longer than 10 seconds), so it tried to remove the file it had saved, but could not", "Claude Code could not finish checking whether git could commit the file, so it tried to remove it, but could not"),
        "saved_path_already_tracked" => ("git already tracks the path it was saved at, under another spelling (for example a Windows short name such as CONNEC~1), so Claude Code tried to remove it rather than leave a file that could be committed, but could not; it can't be saved there until that path is out of git's index", "git already tracks the path it was saved at, under another spelling, so Claude Code tried to remove the file rather than leave one that could be committed, but could not"),
        _ => return None,
    })
}

pub fn put_status_code(status: u16) -> Option<&'static str> {
    Some(match status {
        400 => "put_hash_mismatch",
        403 => "put_refused",
        409 => "put_already_used",
        410 => "put_expired",
        413 => "put_size_mismatch",
        429 | 503 => "put_busy",
        _ => return None,
    })
}

pub fn put_status_after_send(status: u16) -> Option<&'static str> {
    Some(match status {
        408 => "put_too_slow",
        409 => "put_outcome_unknown",
        411 => "put_failed",
        429 | 503 => "put_busy",
        _ => return None,
    })
}

pub fn sign_in_code(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "not_signed_in" => "put_login_refused",
        "refused" => "put_sign_in_refused",
        _ => return None,
    })
}

pub fn storage_failure(code: &str, status: Option<u16>) -> Option<(&'static str, &'static str)> {
    if code == "put_storage_failed" { storage_status_text(status?) } else { None }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceError {
    pub code: String,
    pub reason: Option<String>,
    pub may_have_arrived: Option<bool>,
    pub limit_bytes: Option<u64>,
    pub storage_status: Option<u16>,
    pub answered_by: Option<String>,
}

pub fn service_error(body: &Value) -> Option<ServiceError> {
    let details = body.get("error")?.get("details")?.as_object()?;
    let code = details.get("error_code")?.as_str().filter(|code| !code.is_empty())?;
    Some(ServiceError {
        code: code.to_string(),
        reason: details.str_at("reason").map(str::to_string),
        may_have_arrived: details.bool_at("may_have_arrived"),
        limit_bytes: details.u64_at("limit_bytes").filter(|limit| *limit > 0 && *limit <= 9_007_199_254_740_991),
        storage_status: if code == "send_failed" {
            details.u64_at("storage_status").filter(|status| (100..=599).contains(status)).map(|status| status as u16)
        } else {
            None
        },
        answered_by: details.str_at("answered_by").map(str::to_string),
    })
}

pub fn sign_in_refusal(status: u16, body: &Value, request_id: Option<&str>) -> Option<&'static str> {
    if request_id.is_some_and(|id| !id.is_empty()) || body.str_at("type") != Some("error") {
        return None;
    }
    if body.pointer("/error/details/may_have_arrived").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    let kind = body.pointer("/error/type").and_then(Value::as_str);
    match (status, kind) {
        (401, Some("authentication_error")) => Some("not_signed_in"),
        (400, Some("invalid_request_error")) | (403, Some("permission_error")) => Some("refused"),
        _ => None,
    }
}

pub fn bare_auth_error(body: &Value, request_id: Option<&str>) -> bool {
    !request_id.is_some_and(|id| !id.is_empty())
        && body.str_at("type") == Some("error")
        && body.pointer("/error/type").and_then(Value::as_str) == Some("authentication_error")
        && !body.pointer("/error/details").is_some_and(Value::is_object)
}

pub fn quoted(text: &str) -> String {
    let json = Value::String(text.to_string()).to_string();
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        if (' '..='~').contains(&ch) && ch != '<' && ch != '>' {
            out.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{:04x}", unit));
            }
        }
    }
    out
}

pub fn path_shown(path: &str) -> String {
    const LIMIT: usize = 300;
    let whole = quoted(path);
    if whole.len() <= LIMIT {
        return whole;
    }
    let chars: Vec<char> = path.chars().collect();
    let mut start = chars.len();
    let mut length = 5;
    while start > 0 {
        length += quoted(&chars[start - 1].to_string()).len() - 2;
        if length > LIMIT {
            break;
        }
        start -= 1;
    }
    quoted(&format!("...{}", chars[start..].iter().collect::<String>()))
}

fn head_utf16(text: &str, limit: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > limit {
            break;
        }
        out.push(ch);
    }
    out
}

pub fn short_quoted(text: &str) -> String {
    if text.encode_utf16().count() > 100 { quoted(&format!("{}...", head_utf16(text, 100))) } else { quoted(text) }
}

pub fn tool_shown(name: &str) -> String {
    let plain = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if name.encode_utf16().count() <= 100 && plain { name.to_string() } else { short_quoted(name) }
}

pub fn size_text(bytes: u64) -> String {
    let trim = |value: f64| {
        let text = format!("{value:.1}");
        text.strip_suffix(".0").map(str::to_string).unwrap_or(text)
    };
    let kb = bytes as f64 / 1024.0;
    if kb < 1.0 {
        return format!("{bytes} bytes");
    }
    if format!("{kb:.1}").parse::<f64>().unwrap_or(kb) < 1024.0 {
        return format!("{}KB", trim(kb));
    }
    let mb = kb / 1024.0;
    if format!("{mb:.1}").parse::<f64>().unwrap_or(mb) < 1024.0 {
        return format!("{}MB", trim(mb));
    }
    format!("{}GB", trim(mb / 1024.0))
}

fn error_shown(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.encode_utf16().count() > 1024 { format!("{}\u{2026}", head_utf16(&collapsed, 1024)) } else { collapsed }
}

pub fn not_called(tool: &str) -> String {
    format!("{} was not called.", tool_shown(tool))
}

fn sent_so_far(total: usize, delivered: &[String]) -> String {
    let all = format!("this call's {total} files");
    if delivered.is_empty() {
        return format!(
            "{} Ask the user again before sending.",
            if total == 1 { String::new() } else { format!(" None of {all} had been sent to the connector.") }
        );
    }
    let listed = format!("({}) had already been sent to the connector.", delivered.iter().map(|p| path_shown(p)).collect::<Vec<_>>().join(", "));
    if delivered.len() == total {
        format!(" {} {listed} Tell the user before sending again.", if total == 1 { "This call's file".to_string() } else { format!("All of {all}") })
    } else {
        format!(" {} of {all} {listed} Tell the user, and ask before sending any of them again.", delivered.len())
    }
}

pub fn is_read_failure(code: &str) -> bool {
    matches!(code, "too_large" | "hard_links" | "not_regular" | "moved" | "grew" | "open_failed" | "read_failed")
}

pub fn screen_refusal(path: &str, code: &str, attached_dir_known: bool, tail: &str) -> (String, String) {
    let shown = path_shown(path);
    let text = match code {
        "credential_name" => format!(
            "Cannot send {shown}: its name or folder is one that credentials are kept under, so it is not sent to a connector on Claude's word alone. Tell the user it was not sent{}. {tail}",
            if attached_dir_known { "; if they want it sent, they can attach it to the chat themselves" } else { "" }
        ),
        "too_large" => format!("Cannot send {shown}: files over {} cannot be sent to a connector. {tail}", size_text(MAX_CONNECTOR_FILE)),
        "hard_links" => format!("Cannot send {shown}: the file has more than one hard link, which can point at a file outside the folders this session may read. Tell the user. {tail}"),
        "not_regular" => format!("Cannot send {shown}: it is not a regular file. Send files one at a time, not a folder. {tail}"),
        "name_direction" => format!("Cannot send {shown}: its name contains a character that changes text direction. Tell the user; the file would have to be renamed. {tail}"),
        "too_many_blanks" => format!("Cannot send {shown}: the file's path, or the path it lies at, holds more than {MAX_ODD_BLANKS} blank or invisible characters in all, not counting ordinary spaces (no-break spaces, for example; the quoted path writes each as a code like \\u00a0). Tell the user it was not sent, and that it can be sent once the file, and any folder in its path that has such characters, is renamed without them; an ordinary space can take the place of each. Before it sends a file Claude Code checks its path for a credential file's name in disguise, and it cannot finish that check for a path with this many such characters; that is a limit of the check and says nothing about this file. {tail}"),
        "too_large_total" => format!("Cannot send {shown}: the files of this call are too large together. Send fewer or smaller files. {tail}"),
        "canceled" => format!("{INTERRUPTED} {tail}"),
        _ => {
            let code = if is_read_failure(code) { code } else { "unexpected" };
            return (format!("Could not read {shown}. {tail}"), code.to_string());
        }
    };
    (text, code.to_string())
}

pub fn refusal_text(refusal: &Refusal, tool: &str, total: usize, attached_dir_known: bool) -> (String, String) {
    let code = refusal.code.as_str();
    let w = tool_shown(tool);
    let m = if total == 1 { "this call's file".to_string() } else { format!("this call's {total} files") };
    let delivered = &refusal.delivered;
    let b = delivered.iter().map(|p| path_shown(p)).collect::<Vec<_>>().join(", ");
    let p = if delivered.is_empty() {
        String::new()
    } else {
        let lead = if delivered.len() < total {
            format!("{} of {m}", delivered.len())
        } else if total == 1 {
            "This call's file".to_string()
        } else {
            format!("All of {m}")
        };
        format!(" {lead} ({b}) had already been sent to the connector.")
    };
    let error = error_shown(refusal.error_text.as_deref().unwrap_or_default());
    let z = if error.is_empty() { String::new() } else { format!("The error was: \"{error}\". ") };
    let none_sent = delivered.is_empty();
    let again_word = if none_sent { "calling it" } else { "sending" };
    let underscore = match &refusal.called {
        Value::Bool(false) | Value::Null => not_called(tool),
        Value::Bool(true) => match refusal.repeat {
            Some("sent") => format!("{z}It is not known whether {w} ran.{p} Tell the user before {again_word} again."),
            Some(_) => format!("{w} did not run.{p}{}", if none_sent { "" } else { " Tell the user before sending again." }),
            None if none_sent && total == 1 => format!("{w} did not run."),
            None if none_sent => format!("{w} did not run, and none of {m} had finished sending."),
            None => format!("{w} did not run. {} of {m} ({b}) had already been sent to the connector. Tell the user, and ask before sending any of them again.", delivered.len()),
        },
        other => {
            let lead = if other.as_str() == Some("again") {
                "The connector had answered by asking for the call to be made again, so it is".to_string()
            } else if refusal.error_text.is_none() {
                format!("It is not known whether the connector received the call to {w}, so it is")
            } else {
                "It is".to_string()
            };
            format!("{z}{lead} not known whether {w} ran. No file was sent. Tell the user before calling it again.")
        }
    };
    let s = refusal.path.as_deref().map_or_else(|| "a file".to_string(), path_shown);
    let tell = if none_sent { " Tell the user." } else { "" };
    let ask = if none_sent { " Ask the user before trying again." } else { "" };
    let did_not_run = format!(
        "{w} did not run{}.",
        if none_sent { String::new() } else { format!(", and {} of {m} ({b}) had already been sent to the connector", delivered.len()) }
    );
    let where_it_is = match refusal.storage_status {
        None => "it may be there".to_string(),
        Some(status) => format!(
            "the connector's storage answered HTTP {status}{}. The file may be in it",
            if status == 409 || status == 412 { ", which can mean that it already has a file in that place" } else { "" }
        ),
    };
    let unknown = format!(
        "It is not known whether {s} reached the connector: {where_it_is}, and sending it again may store it twice. {did_not_run} Tell the user, and do not send {} again unless they ask.",
        if none_sent { "it" } else { "any of these files" }
    );
    let u = &underscore;
    let text = match code {
        "path_rejected" => format!("{s} was not sent: it no longer passed Claude Code's checks. The file, or what this session may send, may have changed since the call was checked.{tell} {u}"),
        "credential_name" | "name_direction" | "too_many_blanks" | "too_large" | "too_large_total" | "hard_links" | "not_regular" | "moved"
        | "grew" | "open_failed" | "read_failed" => {
            return screen_refusal(refusal.path.as_deref().unwrap_or_default(), code, attached_dir_known, u);
        }
        "canceled" => {
            let lead = match refusal.repeat {
                None => INTERRUPTED,
                _ if !none_sent => "The call was interrupted after its files had been sent.",
                Some("unsent") => "The call was interrupted before it was repeated.",
                Some(_) => "The call was interrupted while it was being repeated.",
            };
            format!("{lead} {}", if refusal.may_have_arrived { unknown.as_str() } else { u.as_str() })
        }
        "put_hash_mismatch" | "put_size_mismatch" => format!("{s} was not passed on: Claude's upload service did not receive the bytes of the file that was checked. {u}{ask}"),
        "changed" => format!("{s} changed after it was checked, so sending it stopped. {u} Ask the user before sending it as it is now."),
        "put_too_large" => format!(
            "Cannot send {s}: it is larger than {}. {u} Do not retry with this file.{tell}",
            refusal.limit.map_or_else(|| "the receiver takes".to_string(), |limit| format!("the {} the receiver takes", size_text(limit)))
        ),
        "put_no_login" => format!("{s} was not sent: sending files to a connector needs the user to be signed in to claude.ai in Claude Code. Tell the user to sign in with /login. {u}"),
        "put_app_sign_in" => format!("{s} was not sent: the Claude desktop app needs a new sign-in before it sends files to a connector. Tell the user to sign out of Claude in the app and sign in again. {u}"),
        "put_app_refused" => format!("{s} was not sent: the Claude desktop app did not send it. Do not retry. Tell the user. {u}"),
        "put_login_refused" => format!("{s} was not sent: Claude's upload service did not accept this sign-in. Tell the user to sign in again with /login. {u}"),
        "put_sign_in_refused" => format!("{s} was not sent: Claude's sign-in check refused the request, so this file did not reach the connector; its answer does not say why. Do not retry. Tell the user. {u}"),
        "put_account_not_allowed" => format!("{s} was not sent: Claude's upload service does not take files from this sign-in. Do not retry. Tell the user. {u}"),
        "put_network_not_allowed" => format!("{s} was not sent: the organization allows access to Claude only from certain networks, and this request didn't come from one of them. Do not retry until the user has connected from an allowed network. Tell the user. {u}"),
        "put_feature_off" => format!("{s} was not sent: sending files to connectors is not available for this account or its organization. Do not retry. Tell the user. {u}"),
        "put_org_not_allowed" => format!("{s} was not sent: the organization's settings do not allow sending files to connectors. Do not retry. Tell the user; an admin of the organization decides this. {u}"),
        "put_region_not_allowed" => format!("{s} was not sent: sending files to connectors is not available yet for workspaces whose data is kept in the EU. Do not retry. Tell the user. {u}"),
        "put_ip_allowlist_not_allowed" => format!("{s} was not sent: sending files to connectors is not yet available for organizations that allow access only from approved IP addresses, as this one does. Do not retry, from this or another network. Tell the user. {u}"),
        "put_admin_limits_not_allowed" => format!("{s} was not sent: sending files to connectors is not available yet in organizations where an admin or a HIPAA setting can limit which connectors and tools are used, because Claude's upload service cannot check those limits, and this organization is one of them. Do not retry. Tell the user. {u}"),
        "put_cloud_session_not_allowed" => format!("{s} was not sent: Claude's upload service does not take files yet from Claude Code sessions that run in the cloud, nor from chats and tasks that run as one, and it took this request for one of those. Do not retry. Tell the user. {u}"),
        "put_bound_sign_in_not_allowed" => format!("{s} was not sent: Claude's upload service does not take files from the kind of sign-in this request came with: one made for a single session or run, not the user's own sign-in. Do not retry. Tell the user. {u}"),
        "put_sign_in_not_accepted" => format!("{s} was not sent: Claude's upload service cannot use the sign-in this request came with. Do not retry. Tell the user. {u}"),
        "put_sealed_connector_not_allowed" => format!("{s} was not sent: file uploads aren't available yet for a connector whose settings are kept under the organization's own encryption key. Do not retry. Tell the user. {u}"),
        "put_tool_policy_not_allowed" => format!("{s} was not sent: the organization's settings or the user's role don't allow sending files to this connector's tool, or Claude's upload service couldn't check them. Don't retry now. Tell the user their admin can check the settings, and that if the settings already allow it, trying again later may work. {u}"),
        "put_blocked_by_anthropic" => format!("{s} was not sent: Anthropic doesn't allow Claude to send files to this connector, or couldn't confirm that this organization may reach it. Do not retry. Tell the user. {u}"),
        "put_not_available_for_request" => format!("{s} was not sent: Claude's upload service said that sending files to connectors is not available for this request, for a reason this version of Claude Code does not recognize. Do not retry. Tell the user; a newer version of Claude Code may be able to say why. {u}"),
        "put_connector_not_allowed" => format!("{s} was not sent: Claude's upload service does not send files to this connector for this account. Do not retry. Tell the user. {u}"),
        "put_connector_not_verified" => format!("{s} was not sent: Claude's upload service could not confirm that this connector is set up as Anthropic's connector directory lists it, at a listed address and with a listed way of signing in. Do not retry. Tell the user; whoever manages this organization's connectors can check it. Removing it and adding it again from the directory may fix this, but removing it can reset who may use it, withdraw health-data consents given for it and remove extra accounts people added to it. {u}"),
        "put_connector_changed" => format!("{s} was not sent: the connector, or its entry in Anthropic's connector directory, changed recently. {u} Calling the tool again in about ten minutes may work; ask the user first."),
        "put_request_refused" => format!("{s} was not sent: Claude's upload service did not accept the request Claude Code made for it. Do not retry. Tell the user. {u}"),
        "put_target_refused" => format!("{s} was not sent: Claude's upload service refused where or how the connector asked for it to be stored. Do not retry. Tell the user; the connector's maker has to change this. {u}"),
        "put_no_route" => format!("{s} was not sent: Claude's upload service does not take files at this address yet. Do not retry. Tell the user. {u}"),
        "put_refused" => format!("{s} was not sent: Claude's upload service did not take it. Do not retry. Tell the user. {u}"),
        "put_service_fault" => format!("{s} was not passed on: Claude's upload service failed while handling it, a problem on Anthropic's side. {u}{ask}"),
        "put_service_fault_mid_send" => format!("{s} was not sent whole: Claude's upload service failed while passing it on, a problem on Anthropic's side; part of it may be in the connector's storage. {u}{ask}"),
        "put_signed_in_elsewhere" | "put_sign_in_unconfirmed" => format!(
            "{s} was not sent: {}. {w} did not run.{}",
            if code == "put_signed_in_elsewhere" { SIGNED_IN_ELSEWHERE } else { SIGN_IN_UNCONFIRMED },
            sent_so_far(total, delivered)
        ),
        "put_storage_not_connected" => format!("Claude's upload service began to connect to the connector's storage to send {s} there, but could not complete the connection. The service says it sent none of the file on. {u}{ask} If this keeps happening, the connector's storage may not be set up to receive files from Claude yet. The connector's maker can look into that."),
        "put_storage_certificate_refused" => format!("Claude's upload service began to connect to the connector's storage to send {s} there, but did not accept the storage's certificate. The service says it sent none of the file on. Do not retry: the connector's maker has to look at that certificate. {u}{tell}"),
        "put_storage_failed" => match storage_failure(code, refusal.storage_status) {
            Some((_, claude)) => format!(
                "The connector's storage did not take {s}: {claude} {u}{}",
                if refusal.storage_status == Some(413) { format!(" Do not retry with this file.{tell}") } else { ask.to_string() }
            ),
            None => format!(
                "Sending {s} on to the connector's storage failed{} connector should not have the whole file; part of it may be in its storage. {u}{ask}",
                refusal.storage_status.map_or_else(|| ", so the".to_string(), |status| format!(": the storage answered HTTP {status}. The"))
            ),
        },
        "put_try_later" => format!("{s} was not sent: Claude's upload service could not take it just now. {u} Trying again later may work; ask the user first."),
        "put_link_ran_out" => format!("{s} was not sent in this attempt: its upload link ran out before Claude's upload service could take it, so the same upload link cannot be used again. {u} Calling the tool again would start a new upload with a new link, which may work; ask the user first."),
        "put_target_expired" | "upload_target_expired" => format!(
            "{s} was not sent: the connector's upload deadline passed before {}. {u} Don't retry on your own. Tell the user the file wasn't sent, and ask before trying again. A new call starts a new upload with a new deadline and may work.",
            if code == "put_target_expired" { "Claude's upload service could send it on" } else { "the upload started" }
        ),
        "put_incomplete" => format!("{s} did not arrive whole: Claude's upload service did not receive all of it. {u} Trying again may work; ask the user first."),
        "put_busy" => format!("{s} was not sent: Claude's upload service was busy. {u}{ask}"),
        "put_too_slow" => format!("{s} did not arrive whole: the connection was too slow for it to arrive in time. {u}{ask}"),
        "put_not_found" => format!("{s} was not sent: the address the connector named for it was not known to Claude's upload service, or no longer valid. {u}{ask}"),
        "put_network" => format!("{s} did not arrive whole: the connection to Claude's upload service failed before all of it went. {u}{ask}"),
        "put_outcome_unknown" | "put_threw" => unknown,
        "upload_asked_twice" => format!(
            "{}, which Claude Code does not answer. {u}",
            if none_sent { "The connector asked for files again when the call was repeated" } else { "The connector asked for this call's files a second time" }
        ),
        "upload_answer_after_files" => format!(
            "{}, the connector asked for something more, which Claude Code does not answer in a call that sends files, so {w} did not finish.{p} Tell the user before {again_word} again.",
            if none_sent { "When the call was repeated" } else { "After this call's files were sent" }
        ),
        "upload_connection_changed" => format!("The connection to this connector changed after its tools were listed, and it can no longer take files, so the call could not go on. {u}{tell}"),
        "upload_call_failed" => format!("The call to {w} failed. {u}"),
        "signed_in_elsewhere_called_again" | "sign_in_unconfirmed_called_again" => format!(
            "{}, so Claude Code did not finish the call to {w}. {u}",
            if code == "signed_in_elsewhere_called_again" { SIGNED_IN_ELSEWHERE } else { SIGN_IN_UNCONFIRMED }
        ),
        "signed_in_elsewhere_after_files" | "sign_in_unconfirmed_after_files" => format!(
            "{}, so Claude Code did not finish the call to {w}, and {}.{}",
            if code == "signed_in_elsewhere_after_files" { SIGNED_IN_ELSEWHERE } else { SIGN_IN_UNCONFIRMED },
            if refusal.repeat == Some("sent") { format!("it is not known whether {w} ran") } else { format!("{w} did not run") },
            sent_so_far(total, delivered)
        ),
        "upload_repeat_failed" => format!(
            "The call to {w} failed {}. {u}",
            if none_sent { "when it was repeated" } else { "after its files had been sent" }
        ),
        "upload_target_credentials" | "put_url_refused" | "put_header_refused" => format!("{s} was not sent: the connector named a place for it that Claude Code does not send files to. Do not retry: the same call would be refused again. {u}{tell}"),
        "put_client_fault" => format!("{s} was not sent: Claude Code stopped before sending it because of a fault on its own side, in its code or its configuration, not because of the connector or the user's sign-in. Do not retry. Tell the user. {u}"),
        "policy_denied" => format!("{s} was not sent: {POLICY_DENIED} Do not retry. {u}{tell}"),
        "policy_unread" => format!("{s} was not sent: {POLICY_UNREAD} Do not retry. {u}{tell}"),
        "uploads_off" => format!("{s} was not sent: Claude Code stopped sending files to connectors in this session while the call was under way. Do not retry. {u}{tell}"),
        "egress_blocked" | "essential_traffic" => format!("{s} was not sent: files cannot be sent from this session. Do not retry. {u}{tell}"),
        "put_expired" | "put_already_used" | "put_failed" | "put_bad_answer" => format!("{s} could not be sent. {u}{ask}"),
        _ => {
            let malformed = MALFORMED.iter().find(|name| code.strip_prefix("upload_answer_") == Some(**name));
            return match malformed {
                Some(&"state_only") => (
                    format!(
                        "The connector's answer was not one Claude Code can act on: {}. {w} did not finish.{p} Tell the user before {again_word} again.",
                        super::malformed_text("state_only").unwrap_or_default()
                    ),
                    code.to_string(),
                ),
                Some(name) => (
                    format!(
                        "The connector's answer was not one Claude Code can act on: {}. Do not retry: the same call would be refused again. {}{tell}",
                        super::malformed_text(name).unwrap_or_default(),
                        if *name == "other_input" { format!("{w} did not finish.") } else { u.clone() }
                    ),
                    code.to_string(),
                ),
                None => (format!("The connector's answer was not one Claude Code can act on. {u}"), "unexpected".into()),
            };
        }
    };
    (text, code.to_string())
}

pub fn uploads_off_text(path: Option<&str>, tool: &str, flag: Option<&str>, none_sent: bool) -> String {
    let s = path.map_or_else(|| "a file".to_string(), path_shown);
    let u = not_called(tool);
    let tell = if none_sent { " Tell the user." } else { "" };
    match flag {
        Some("off") => format!("{s} was not sent: sending files to connectors was turned off while the call was under way. Do not retry. {u}{tell}"),
        Some("unknown") => format!("{s} was not sent: while the call was under way Claude Code could no longer tell whether sending files to connectors is on. {u}{tell}"),
        _ => format!("{s} was not sent: Claude Code stopped sending files to connectors in this session while the call was under way. Do not retry. {u}{tell}"),
    }
}

pub fn cannot_ask(non_interactive: bool, prompt_tool: Option<&str>) -> bool {
    non_interactive && !prompt_tool.is_some_and(|tool| tool != "none")
}

pub fn ask_message(message: &str, may_send: bool) -> String {
    if may_send { format!("{message}\n{NOT_SENT_UNLESS_ALLOWED}") } else { message.to_string() }
}

#[derive(Clone, Debug, Default)]
pub struct PathContext<'a> {
    pub mode: &'a str,
    pub avoid_prompts: bool,
    pub agent_cannot_prompt: bool,
    pub restricted: bool,
    pub read_rules: bool,
    pub read_block: &'a str,
    pub attached_dir: Option<&'a str>,
    pub background_job: Option<bool>,
}

pub fn credential_name_refusal(path: &str, ctx: &PathContext, tail: &str) -> String {
    let advice = if ctx.attached_dir.is_none() { "Tell the user it was not attached." } else { "If the user wants it sent, ask them to attach it to the chat themselves." };
    format!("Cannot attach \"{path}\": its name or folder is one that credentials are kept under (such as .env, a .pem or .key file, or .ssh), so it is not sent on Claude's word alone. {advice} {tail}")
}

pub fn unreadable_refusal(path: &str, ctx: &PathContext, tail: &str) -> String {
    let advice = match ctx.attached_dir {
        None => "Ask the user to share the file with this session, or to add its folder with /add-dir.".to_string(),
        Some(dir) => format!("Files the user attached to this chat are usually in {dir}; give the full path of one of those. If the file is not there, ask the user to attach it to the chat."),
    };
    format!("Cannot attach \"{path}\": only files this session is allowed to read can be attached. {advice} {tail}")
}

pub fn tmp_refusal(path: &str, scratch: Option<&str>, tail: &str, temp_owned: bool) -> Option<String> {
    let scratch = scratch.filter(|dir| *dir != "/" && !format!("{dir}/").starts_with("/tmp/"))?;
    let normal = normalize_posix(path);
    let under_tmp = normal.strip_prefix("/tmp/").is_some_and(|rest| !rest.is_empty() && !rest.starts_with("claude"));
    (under_tmp && !temp_owned).then(|| {
        format!("Cannot attach \"{path}\": files under /tmp are not attached. If you made this file, copy it into {scratch} and make the call again with the copy's path. {tail}")
    })
}

fn normalize_posix(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute { format!("/{joined}") } else { joined }
}

pub fn named_fork_refusal(path: &str, place: &str, tail: &str) -> String {
    format!("Cannot send {path} {place}: this path goes through a file's named fork (a part spelled \"..namedfork\"), and no file is sent to a connector by such a path, wherever it lies. To send that file, give its own path, without the fork. {tail}")
}

pub fn outside_refusal(path: &str, place: &str, ctx: &PathContext, tail: &str, in_folders: bool, several_files: bool) -> String {
    let block = ctx.read_block;
    if let Some(record_kept) = ctx.background_job {
        let blocks_reads = !block.is_empty();
        let advice = if blocks_reads {
            format!(
                "This session also blocks reads outside its working directories ({block}), so an attached file is sent only if {} the Read tool read it. To send this file, the user can run Claude Code in a terminal, with no background job, and ask there.",
                if block.contains(" and ") { "those settings let" } else { "that setting lets" }
            )
        } else {
            "To send this file, the user can run Claude Code in a terminal, with no background job, and ask there. Or, if this chat is open in claude.ai, the user can attach the file to it there.".to_string()
        };
        return if record_kept {
            format!("Cannot send {path} {place}: this session runs a background job, and from a background job only a file the user attached to the chat since the job last started can be sent to a connector; a file attached before it restarted, or before a window took it over, has to be attached again. {advice} {tail}")
        } else {
            format!("Cannot send {path} {place}: this session runs a background job, and a background job can send to a connector only a file that Claude Code has on record as attached by the user. This session keeps no such record, so no file can be sent from it, not even one attached to the chat. To send this file, the user can run Claude Code in a terminal, with no background job, and ask there. {tail}\n")
        };
    }
    let lead = format!("Cannot send {path} {place}");
    let why = if ctx.mode == "dontAsk" {
        Some("in dontAsk mode Claude Code cannot ask the user, and it sends no file to a connector without asking")
    } else if ctx.avoid_prompts {
        Some(if ctx.agent_cannot_prompt {
            "this agent cannot show Claude Code's prompt, and no file is sent to a connector without one"
        } else {
            "permissions.denyInsteadOfPrompting keeps Claude Code from asking the user, and it sends no file to a connector without asking"
        })
    } else {
        None
    };
    if let Some(why) = why {
        return format!("{lead}: {why}. Tell the user. {tail}");
    }
    let attached = ctx.attached_dir.map_or_else(String::new, |dir| format!(" Files the user attached to this chat are usually in {dir}."));
    if in_folders {
        return format!("{lead}: there is no such file, or this session may not read or send it. Check the path; a link that leads out of this session's folders is not followed.{attached} {tail}");
    }
    if ctx.restricted || ctx.read_rules {
        return format!(
            "{lead}: {}, only files in the folder Claude Code started in and in folders added for this session can be sent. The user can add a folder with /add-dir (\"Yes, for this session\") or start Claude Code there.{attached} {tail}",
            if ctx.restricted { "under --restricted".to_string() } else { "where this session has Read deny or ask rules".to_string() }
        );
    }
    format!(
        "{lead}: there is no such file, or Claude Code does not send it from outside this session's folders (for example a link, a folder, a file that is too large or named like a credential, one of Claude Code's own files, {}or one that is not in the user's home or temporary folder, on that folder's own disk). Claude Code does not say which, so that a refusal cannot show what is there.{} If the path is right, the user can add its folder with /add-dir (\"Yes, for this session\"), or start Claude Code there, and ask again.{attached} {tail}",
        if block.is_empty() { String::new() } else { format!("one that {block} covers, ") },
        if several_files { " This may be about any of this call's files, or about how many the approval prompt can list: send one per call." } else { "" }
    )
}

pub fn read_refusal(path: &str, code: &str, limit: u64, tail: &str) -> Option<(String, &'static str)> {
    Some(match code {
        "too_large" => (format!("Cannot attach \"{path}\": files over {} MiB cannot be attached. {tail}", limit as f64 / 1_048_576.0), "too_large"),
        "hard_links" => (format!("Cannot attach \"{path}\": the file has more than one hard link, which can point at a file outside the folders this session may read. Copy the file and attach the copy. {tail}"), "hard_links"),
        "not_regular" => (format!("Cannot attach \"{path}\": it is not a regular file. Attach files one at a time, not a folder. {tail}"), "not_regular"),
        "moved" => (format!("Could not read \"{path}\". {tail}"), "moved"),
        "grew" => (format!("Could not read \"{path}\". {tail}"), "grew"),
        "open_failed" => (format!("Could not read \"{path}\". {tail}"), "open_failed"),
        "read_failed" => (format!("Could not read \"{path}\". {tail}"), "read_failed"),
        _ => return None,
    })
}

pub fn screen_reason(telemetry_message: &str) -> Option<&'static str> {
    Some(match telemetry_message {
        "claudeInChrome/fileUpload: path read not allowed by session permissions" => "read_not_allowed",
        "claudeInChrome/fileUpload: path matches a read deny rule" => "read_deny_rule",
        "claudeInChrome/fileUpload: path matches a read ask rule" => "read_ask_rule",
        "claudeInChrome/fileUpload: Read tool denied or ask-gated for this session" => "read_tool_restricted",
        "claudeInChrome/fileUpload: path outside the working directories under the read block"
        | "fileInputs/screenPath: read block refused a file the upload screen passed" => "read_block",
        "claudeInChrome/fileUpload: restricted mode refused a file only an allow rule opens"
        | "fileInputs/screenPath: restricted mode refused a file the upload screen passed" => "restricted_mode",
        "claudeInChrome/fileUpload: kernel or device path, or one of Claude Code's own credentials" => "own_credential_or_device",
        "claudeInChrome/fileUpload: a file in the folder of browser downloads" => "browser_download",
        "claudeInChrome/fileUpload: network path rejected before filesystem access" | "claudeInChrome/fileUpload: network path rejected" => "network_path",
        "claudeInChrome/fileUpload: over-long path rejected" => "too_long",
        "claudeInChrome/fileUpload: suspicious Windows path pattern rejected" | "claudeInChrome/fileUpload: path through a named fork rejected" => "odd_spelling",
        "claudeInChrome/fileUpload: unvettable path ancestry rejected before filesystem access" => "unvettable_ancestry",
        _ => return None,
    })
}

pub fn odd_name(name: &str) -> bool {
    name.chars().any(|c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}') || c.is_control())
}

pub fn plain_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && name.encode_utf16().count() <= 255 && !name.contains(['/', '\\']) && !odd_name(name)
}

pub const RESULT_FILE_CAP: &str = "Claude Code downloads at most 1,000 files from one tool result (10 in a cloud session)";
const LISTED_SAVES: usize = 10;
pub const MARK_NOT_UNDONE: (&str, &str) = (
    "Claude Code could not write the record that marks it as a connector download, so it tried to remove the file it had saved, but could not",
    "Claude Code could not save the note that marks this file as a connector download, so it tried to remove the file, but could not",
);
static WWW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bwww\.").expect("www pattern"));

const FOLDER_FAILURES: [&str; 4] = ["folder_not_usable", "folder_tracked_by_git", "folder_is_repository", "folder_not_kept_out_of_git"];

pub fn download_reason(code: &str) -> String {
    download_failure_short(code)
        .map(str::to_string)
        .or_else(|| download_failure(code).map(|text| text.split("; ").next().unwrap_or(text).to_string()))
        .unwrap_or_default()
}

pub fn download_failure_line(index: usize, count: usize, code: &str, folder: Option<&str>) -> String {
    let reason = download_failure(code).unwrap_or_default();
    let offered = format!("Offered file {} of {count}", index + 1);
    if code == "over_result_cap" && index + 1 < count {
        return format!("Offered files {} to {count} were not downloaded: {RESULT_FILE_CAP}.", index + 1);
    }
    if code == "save_unknown" {
        return format!("{offered}: {reason}.");
    }
    if code == "could_not_name" {
        return format!("{offered} was downloaded, but not as usual: {reason}.");
    }
    let folder = folder.filter(|_| FOLDER_FAILURES.contains(&code)).map_or_else(String::new, |dir| format!(" The folder is \"{dir}\"."));
    format!("{offered} was not downloaded: {reason}.{folder}")
}

pub fn left_behind(saved: bool, place: Option<&str>, code: &str) -> String {
    if code == "could_not_name" {
        if let Some(place) = place {
            return format!(" The whole file is {place}; under that name a PDF or picture can't be opened as one. Tell the person.");
        }
    }
    let place = place.map_or_else(
        || format!("in the folder that was at connector-downloads when the download began; that folder was moved or replaced while the file was being {}", if saved { "saved" } else { "downloaded" }),
        str::to_string,
    );
    if saved {
        format!(" The saved file may remain {place}. Tell the person, who may want to delete it.")
    } else {
        format!(" What had been written was not removed: a copy, possibly incomplete, may remain {place}. Don't use it as the file; tell the person, who may want to delete it.")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLine {
    pub direction: String,
    pub state: LineState,
    pub file_name: String,
    pub connector_name: String,
    pub saved_as: Option<String>,
    pub file_index: usize,
    pub file_count: usize,
    pub grouped_files: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LineState {
    Word(String),
    Refused { refused: String, left_behind: bool },
}

fn quoted_or(text: &str, fallback: &str) -> String {
    if text.is_empty() { fallback.to_string() } else { format!("\"{text}\"") }
}

pub fn fetched_summary(lines: &[FileLine]) -> Option<String> {
    let fetched: Vec<&FileLine> = lines
        .iter()
        .filter(|line| line.direction == "fetching" && matches!(&line.state, LineState::Word(word) if matches!(word.as_str(), "running" | "done" | "kept")))
        .collect();
    let first = fetched.first()?;
    let mut apps: Vec<String> = Vec::new();
    for line in &fetched {
        let app = quoted_or(&line.connector_name, "a connector");
        if !apps.contains(&app) {
            apps.push(app);
        }
    }
    let running = matches!(&first.state, LineState::Word(word) if word == "running");
    let verb = if running { "will be" } else if fetched.len() == 1 { "was" } else { "were" };
    let subject = if fetched.len() == 1 {
        let name = quoted_or(&first.file_name, "");
        if name.is_empty() { "The file".to_string() } else { name }
    } else {
        format!("{} files", fetched.len())
    };
    let joined = match apps.as_slice() {
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
        [] => String::new(),
    };
    Some(format!("{subject} {verb} saved from {joined}. Download from apps you trust."))
}

pub fn files_notice(lines: &[FileLine], shown_path: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let done: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.direction == "fetching" && matches!(&line.state, LineState::Word(word) if word == "done"))
        .map(|(index, _)| index)
        .collect();
    let folded: Vec<usize> = if done.len() > LISTED_SAVES + 1 { done[LISTED_SAVES..].to_vec() } else { Vec::new() };
    let mut out: Vec<String> = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| !folded.contains(index))
        .map(|(_, line)| {
            let name = WWW.replace_all(&line.file_name, "www-").into_owned();
            let d = format!(
                "{}{}",
                if name.is_empty() { "the file".to_string() } else { format!("\"{name}\"") },
                if line.file_count > 1 { format!(" ({} of {})", line.file_index, line.file_count) } else { String::new() }
            );
            if line.direction == "sending" {
                return format!("sent {d} to {}", quoted_or(&line.connector_name, "the connector"));
            }
            let shown = line.saved_as.as_deref().and_then(&shown_path);
            let left = match &shown {
                None => "Part or all of the file may have been left behind.".to_string(),
                Some(place) => format!("Part or all of the file may remain at {place}."),
            };
            match &line.state {
                LineState::Word(word) if word == "done" => format!("saved {d}{}", shown.as_ref().map_or_else(String::new, |place| format!(" to {place}"))),
                LineState::Word(word) if word == "kept" => format!("kept {d} under a temporary name{}", shown.as_ref().map_or_else(String::new, |place| format!(" at {place}"))),
                LineState::Word(word) => format!("stopped downloading {d}. {}", if word == "stopped-maybe-saved" { left.as_str() } else { "The file was not saved." }),
                LineState::Refused { refused, left_behind } => format!(
                    "{} not downloaded{}.{}",
                    match line.grouped_files {
                        None => format!("{d} was"),
                        Some(group) => format!("{group}{} files were", if group < line.file_count { format!(" of the {}", line.file_count) } else { String::new() }),
                    },
                    if refused.is_empty() { String::new() } else { format!(": {refused}") },
                    if *left_behind { format!(" {left}") } else { String::new() }
                ),
            }
        })
        .collect();
    if !folded.is_empty() {
        out.push(format!("saved {} more files", folded.len()));
    }
    if let Some(summary) = fetched_summary(lines) {
        out.push(summary);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_long_path_keeps_its_tail() {
        let path = format!("/{}", "a".repeat(400));
        let shown = path_shown(&path);
        assert!(shown.starts_with("\"..."));
        assert!(shown.len() <= 300);
        assert_eq!(quoted("é<"), "\"\\u00e9\\u003c\"");
    }

    #[test]
    fn a_service_error_maps_through_its_reason() {
        assert_eq!(service_reason("uploads_not_available", Some("region")), Some("put_region_not_allowed"));
        assert_eq!(service_reason("uploads_not_available", None), Some("put_feature_off"));
        assert_eq!(service_code("busy"), Some("put_busy"));
        let body = json!({ "error": { "details": { "error_code": "send_failed", "storage_status": 413 } } });
        assert_eq!(service_error(&body).unwrap().storage_status, Some(413));
    }

    #[test]
    fn refusals_say_what_ran_and_what_went() {
        let refusal = Refusal { code: "put_busy".into(), path: Some("/a.txt".into()), called: json!(true), ..Default::default() };
        let (text, code) = refusal_text(&refusal, "create_file", 1, false);
        assert_eq!(code, "put_busy");
        assert_eq!(text, "\"/a.txt\" was not sent: Claude's upload service was busy. create_file did not run. Ask the user before trying again.");
        let malformed = Refusal { code: "upload_answer_uploads".into(), called: json!(true), ..Default::default() };
        assert!(refusal_text(&malformed, "t", 1, false).0.starts_with("The connector's answer was not one Claude Code can act on: its uploads is missing or is not a list."));
    }

    #[test]
    fn sizes_read_like_the_reference() {
        assert_eq!(size_text(MAX_CONNECTOR_FILE), "499MB");
        assert_eq!(size_text(512), "512 bytes");
        assert_eq!(size_text(1536), "1.5KB");
    }
}
