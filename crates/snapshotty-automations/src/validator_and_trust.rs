use std::collections::{BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::models::{
    Automation, AutomationAskChoice, AutomationConditionOtherwise, AutomationFailurePolicy,
    AutomationFileKind, AutomationLinkStyle, AutomationPayloadKind, AutomationScriptOutput,
    AutomationShortcutInput, AutomationShortcutOutput, AutomationStep, AutomationStepAction,
    AutomationStepContent, AutomationStepKind, AutomationUploadDestination,
    AutomationWebhookBodyKind,
};
use crate::store_and_toml::AutomationSecretStore;

// =============================================================================
// Control Flow Limits
// =============================================================================

pub struct AutomationControlLimits;

impl AutomationControlLimits {
    /// Maximum nesting depth for `RunAutomation` / `Ask` chains (`A -> B -> C` allowed; depth > 3 rejected).
    pub const MAX_DEPTH: usize = 3;
}

// =============================================================================
// Webhook URL & Header Policy
// =============================================================================

pub struct AutomationWebhookPolicy;

impl AutomationWebhookPolicy {
    /// Validates a rendered webhook URL: must be `https://` with a non-empty host,
    /// or `http://` strictly targeting loopback (`localhost`, `127.0.0.1`, `[::1]`).
    pub fn validated_url(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        let (scheme, rest) = trimmed.split_once("://")?;
        let scheme_lower = scheme.to_ascii_lowercase();
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() {
            return None;
        }
        let host = if authority.starts_with('[') {
            let end = authority.find(']')?;
            &authority[..=end]
        } else {
            authority.split(':').next().unwrap_or("")
        };
        if host.is_empty() {
            return None;
        }
        if scheme_lower == "https" {
            return Some(trimmed.to_string());
        }
        if scheme_lower == "http" && Self::is_loopback(host) {
            return Some(trimmed.to_string());
        }
        None
    }

    /// Edit-time check on an unrendered webhook URL template.
    pub fn is_acceptable_template(template: &str) -> bool {
        let trimmed = template.trim().to_ascii_lowercase();
        if trimmed.starts_with("https://") {
            return trimmed.len() > "https://".len();
        }
        if trimmed.starts_with("{secret:") {
            return true;
        }
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            if trimmed.starts_with(&format!("http://{host}")) {
                return true;
            }
        }
        false
    }

    pub fn is_loopback(host: &str) -> bool {
        let lowered = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
        matches!(lowered.as_str(), "localhost" | "127.0.0.1" | "::1")
    }

    pub fn is_web_url(raw: &str) -> bool {
        let trimmed = raw.trim();
        let Some((scheme, rest)) = trimmed.split_once("://") else {
            return false;
        };
        let scheme_lower = scheme.to_ascii_lowercase();
        if scheme_lower != "https" && scheme_lower != "http" {
            return false;
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        !authority.is_empty() && !authority.chars().any(char::is_whitespace)
    }

    pub fn is_valid_header_name(name: &str) -> bool {
        !name.is_empty()
            && name.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                    )
            })
    }
}

// =============================================================================
// Step Payload Kind Contracts (`accepts` & `produces`)
// =============================================================================

pub fn step_accepts(action: &AutomationStepAction) -> BTreeSet<AutomationPayloadKind> {
    match action {
        AutomationStepAction::CopyImage
        | AutomationStepAction::CopyFile
        | AutomationStepAction::UploadAndCopyLink(_)
        | AutomationStepAction::ShowQuickAccess
        | AutomationStepAction::Upload(_)
        | AutomationStepAction::SaveToFolder(_)
        | AutomationStepAction::Reveal => AutomationPayloadKind::files(),

        AutomationStepAction::OpenAnnotate
        | AutomationStepAction::ApplyCanvasPreset(_)
        | AutomationStepAction::Resize(_)
        | AutomationStepAction::Convert(_)
        | AutomationStepAction::StripMetadata
        | AutomationStepAction::Ocr(_)
        | AutomationStepAction::Pin
        | AutomationStepAction::Redact(_)
        | AutomationStepAction::AiAnnotate(_) => BTreeSet::from([AutomationPayloadKind::Image]),

        AutomationStepAction::ConvertToGif(_) => BTreeSet::from([AutomationPayloadKind::Video]),
        AutomationStepAction::Translate(_) => BTreeSet::from([AutomationPayloadKind::Text]),
        AutomationStepAction::CopyLink(_) => BTreeSet::from([AutomationPayloadKind::Link]),

        AutomationStepAction::CopyText(tpl) => {
            if tpl.uses_text() {
                BTreeSet::from([AutomationPayloadKind::Text])
            } else if tpl.uses_link() {
                BTreeSet::from([AutomationPayloadKind::Link])
            } else {
                AutomationPayloadKind::all()
            }
        }

        AutomationStepAction::Webhook(cfg) => {
            if cfg.body_kind == AutomationWebhookBodyKind::Multipart {
                AutomationPayloadKind::files()
            } else {
                AutomationPayloadKind::all()
            }
        }

        AutomationStepAction::RunShortcut(cfg) => match cfg.input {
            AutomationShortcutInput::File => AutomationPayloadKind::files(),
            AutomationShortcutInput::Text => BTreeSet::from([AutomationPayloadKind::Text]),
            AutomationShortcutInput::Link => BTreeSet::from([AutomationPayloadKind::Link]),
            AutomationShortcutInput::None => AutomationPayloadKind::all(),
        },

        AutomationStepAction::OpenInApp(_) => {
            let mut set = AutomationPayloadKind::files();
            set.insert(AutomationPayloadKind::Link);
            set
        }

        AutomationStepAction::Notify
        | AutomationStepAction::RunScript(_)
        | AutomationStepAction::ShareSheet(_)
        | AutomationStepAction::Condition(_)
        | AutomationStepAction::Stop
        | AutomationStepAction::RunAutomation(_)
        | AutomationStepAction::Ask(_) => AutomationPayloadKind::all(),
    }
}

pub fn step_produces(
    action: &AutomationStepAction,
    given: &BTreeSet<AutomationPayloadKind>,
) -> BTreeSet<AutomationPayloadKind> {
    let mut next = given.clone();
    match action {
        AutomationStepAction::Ocr(_) | AutomationStepAction::AiAnnotate(_) => {
            next.insert(AutomationPayloadKind::Text);
        }
        AutomationStepAction::ConvertToGif(_) => {
            next.remove(&AutomationPayloadKind::Video);
            next.insert(AutomationPayloadKind::Gif);
        }
        AutomationStepAction::Upload(_) | AutomationStepAction::UploadAndCopyLink(_) => {
            next.insert(AutomationPayloadKind::Link);
        }
        AutomationStepAction::Webhook(cfg) => {
            if cfg.response_to_text {
                next.insert(AutomationPayloadKind::Text);
            }
            if cfg.trimmed_response_link_path().is_some() {
                next.insert(AutomationPayloadKind::Link);
            }
        }
        AutomationStepAction::RunScript(cfg) => match cfg.output {
            AutomationScriptOutput::Ignore => {}
            AutomationScriptOutput::Text => {
                next.insert(AutomationPayloadKind::Text);
            }
            AutomationScriptOutput::Link => {
                next.insert(AutomationPayloadKind::Link);
            }
            AutomationScriptOutput::File => {
                next.insert(AutomationPayloadKind::Image);
            }
        },
        AutomationStepAction::RunShortcut(cfg) => match cfg.output {
            AutomationShortcutOutput::Ignore => {}
            AutomationShortcutOutput::Text => {
                next.insert(AutomationPayloadKind::Text);
            }
            AutomationShortcutOutput::File => {
                next.insert(AutomationPayloadKind::Image);
            }
        },
        _ => {}
    }
    next
}

// =============================================================================
// Trust Tiers & Import Review Rules (M4 / M5 / M6 / M7)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationTrustTier {
    Local = 0,
    Network = 1,
    Code = 2,
}

pub struct AutomationTrust;

impl AutomationTrust {
    pub fn tier(action: &AutomationStepAction) -> AutomationTrustTier {
        match action {
            AutomationStepAction::RunScript(_) | AutomationStepAction::RunShortcut(_) => {
                AutomationTrustTier::Code
            }
            AutomationStepAction::Upload(_)
            | AutomationStepAction::UploadAndCopyLink(_)
            | AutomationStepAction::Translate(_)
            | AutomationStepAction::Webhook(_)
            | AutomationStepAction::AiAnnotate(_) => AutomationTrustTier::Network,
            _ => AutomationTrustTier::Local,
        }
    }

    /// Steps whose import requires user review in the editor:
    /// webhook, custom-uploader upload, script/shortcut, AI Describe, and RunAutomation/Ask.
    pub fn needs_review_when_imported(action: &AutomationStepAction) -> bool {
        match action {
            AutomationStepAction::Webhook(_)
            | AutomationStepAction::RunScript(_)
            | AutomationStepAction::RunShortcut(_)
            | AutomationStepAction::RunAutomation(_)
            | AutomationStepAction::Ask(_)
            | AutomationStepAction::AiAnnotate(_) => true,
            AutomationStepAction::Upload(cfg) => {
                cfg.destination != AutomationUploadDestination::Default
            }
            _ => Self::tier(action) == AutomationTrustTier::Code,
        }
    }

    /// Foreign-content event triggers (`ClipboardChange`, `FolderWatch`) are never allowed
    /// to execute automations reaching code steps (`event_code_not_allowed`).
    pub fn event_code_allowed(
        hands_in_foreign_content: bool,
        effective_max_trust: AutomationTrustTier,
    ) -> bool {
        !(hands_in_foreign_content && effective_max_trust == AutomationTrustTier::Code)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationReviewSubject {
    pub external_invocation: bool,
    pub steps: Vec<AutomationStep>,
}

impl Automation {
    pub fn accepts_file(&self, file_kind: AutomationFileKind) -> bool {
        let payload_kind = AutomationPayloadKind::from(file_kind);
        self.active_actions()
            .into_iter()
            .any(|action| step_accepts(action).contains(&payload_kind))
    }

    /// Highest trust tier among enabled, supported steps directly in this automation.
    pub fn max_trust(&self) -> AutomationTrustTier {
        self.active_actions()
            .into_iter()
            .map(AutomationTrust::tier)
            .max()
            .unwrap_or(AutomationTrustTier::Local)
    }

    pub fn contains_code_steps(&self) -> bool {
        self.max_trust() == AutomationTrustTier::Code
    }

    pub fn referenced_automation_ids(&self) -> Vec<Uuid> {
        self.active_actions()
            .into_iter()
            .flat_map(AutomationStepAction::referenced_automation_ids)
            .collect()
    }

    /// Returns `[self, ...]` plus every automation reachable via `RunAutomation` or `Ask`
    /// (cycle-safe BFS, each visited at most once).
    pub fn reachable_automations<'a, F>(&self, lookup: F) -> Vec<Automation>
    where
        F: Fn(Uuid) -> Option<&'a Automation>,
    {
        let mut result = vec![self.clone()];
        let mut seen = BTreeSet::from([self.id]);
        let mut queue: VecDeque<Uuid> = self.referenced_automation_ids().into_iter().collect();

        while let Some(next_id) = queue.pop_front() {
            if !seen.insert(next_id) {
                continue;
            }
            if let Some(target) = lookup(next_id) {
                queue.extend(target.referenced_automation_ids());
                result.push(target.clone());
            }
        }
        result
    }

    /// Highest trust tier across `self` and all reachable referenced automations.
    pub fn effective_max_trust<'a, F>(&self, lookup: F) -> AutomationTrustTier
    where
        F: Fn(Uuid) -> Option<&'a Automation>,
    {
        self.reachable_automations(lookup)
            .iter()
            .map(Automation::max_trust)
            .max()
            .unwrap_or(AutomationTrustTier::Local)
    }

    pub fn has_review_sensitive_steps(&self) -> bool {
        self.steps.iter().any(|step| {
            step.action()
                .is_some_and(AutomationTrust::needs_review_when_imported)
        })
    }

    pub fn review_subject(&self) -> AutomationReviewSubject {
        let sensitive = self
            .steps
            .iter()
            .filter_map(|step| {
                let action = step.action()?;
                if !AutomationTrust::needs_review_when_imported(action) {
                    return None;
                }
                Some(AutomationStep {
                    id: Uuid::nil(),
                    content: AutomationStepContent::Action(action.clone()),
                    enabled: step.enabled,
                    on_failure: AutomationFailurePolicy::Stop,
                })
            })
            .collect();
        AutomationReviewSubject {
            external_invocation: self.external_invocation,
            steps: sensitive,
        }
    }

    /// Applies the M4/M5/M6 import review rule against `existing` stored on this machine.
    /// `allow_external_code` is never imported from files.
    pub fn flagged_for_review(&self, existing: Option<&Automation>) -> Automation {
        let mut copy = self.clone();
        copy.allow_external_code = existing.map(|e| e.allow_external_code).unwrap_or(false);
        if !copy.has_review_sensitive_steps() {
            copy.needs_review = false;
            return copy;
        }
        if let Some(existing) = existing
            && !existing.needs_review
            && existing.review_subject() == copy.review_subject()
        {
            copy.needs_review = false;
        } else {
            copy.needs_review = true;
        }
        copy
    }

    /// True when the validator reports at least one non-blocking `MissingConfig` setup issue.
    pub fn needs_setup(&self) -> bool {
        AutomationChainValidator::validate(self)
            .iter()
            .any(AutomationChainIssue::needs_setup)
    }
}

// =============================================================================
// Static Path-Sensitive Chain Validator
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationMissingField {
    Folder,
    Template,
    CanvasPreset,
    OptimizePreset,
    Uploader,
    WebhookUrl,
    Script,
    Shortcut,
    App,
    Secret(String),
    Automation,
    Choices,
    Condition,
    SkipRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationChainIssueReason {
    Needs(BTreeSet<AutomationPayloadKind>),
    MissingConfig(AutomationMissingField),
    Recursion,
    TargetCannotRun,
    RedactAfterNetwork,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationChainIssue {
    pub step_id: Uuid,
    pub reason: AutomationChainIssueReason,
}

impl AutomationChainIssue {
    pub fn blocks_run(&self) -> bool {
        matches!(
            self.reason,
            AutomationChainIssueReason::Needs(_)
                | AutomationChainIssueReason::Recursion
                | AutomationChainIssueReason::TargetCannotRun
                | AutomationChainIssueReason::MissingConfig(AutomationMissingField::Condition)
        )
    }

    pub fn is_warning(&self) -> bool {
        self.reason == AutomationChainIssueReason::RedactAfterNetwork
    }

    pub fn needs_setup(&self) -> bool {
        !self.blocks_run() && !self.is_warning()
    }
}

pub struct AutomationValidationChecks<'a> {
    pub canvas_preset_exists: &'a dyn Fn(Uuid) -> bool,
    pub uploader_exists: &'a dyn Fn(Uuid) -> bool,
    pub secret_exists: &'a dyn Fn(&str) -> bool,
    pub automation_lookup: &'a dyn Fn(Uuid) -> Option<Automation>,
}

impl Default for AutomationValidationChecks<'static> {
    fn default() -> Self {
        Self {
            canvas_preset_exists: &|_| true,
            uploader_exists: &|_| true,
            secret_exists: &|_| true,
            automation_lookup: &|_| None,
        }
    }
}

type Paths = BTreeSet<BTreeSet<AutomationPayloadKind>>;

struct Analysis {
    issues: Vec<AutomationChainIssue>,
    exits: Paths,
}

pub struct AutomationChainValidator;

impl AutomationChainValidator {
    pub fn validate(automation: &Automation) -> Vec<AutomationChainIssue> {
        let checks = AutomationValidationChecks::default();
        Self::validate_with_checks(automation, None, &checks)
    }

    pub fn validate_with_lookup<'a, F>(
        automation: &Automation,
        lookup: F,
    ) -> Vec<AutomationChainIssue>
    where
        F: Fn(Uuid) -> Option<Automation> + 'a,
    {
        let checks = AutomationValidationChecks {
            canvas_preset_exists: &|_| true,
            uploader_exists: &|_| true,
            secret_exists: &|_| true,
            automation_lookup: &lookup,
        };
        Self::validate_with_checks(automation, None, &checks)
    }

    pub fn validate_with_checks(
        automation: &Automation,
        initial_kinds: Option<BTreeSet<AutomationPayloadKind>>,
        checks: &AutomationValidationChecks<'_>,
    ) -> Vec<AutomationChainIssue> {
        let migrated = automation.migrated();
        let initial = initial_kinds.unwrap_or_else(|| migrated.source.initial_payload_kinds());
        let initial_paths = BTreeSet::from([initial]);
        let mut issues =
            Self::analyze(&migrated.steps, initial_paths, &[migrated.id], checks).issues;
        for warn in Self::redact_order_issues(&migrated.steps) {
            if !issues.contains(&warn) {
                issues.push(warn);
            }
        }
        issues
    }

    pub fn blocking_issues<'a, F>(automation: &Automation, lookup: F) -> Vec<AutomationChainIssue>
    where
        F: Fn(Uuid) -> Option<Automation> + 'a,
    {
        Self::validate_with_lookup(automation, lookup)
            .into_iter()
            .filter(AutomationChainIssue::blocks_run)
            .collect()
    }

    fn redact_order_issues(steps: &[AutomationStep]) -> Vec<AutomationChainIssue> {
        let mut sent_off = false;
        let mut issues = Vec::new();
        for step in steps.iter().filter(|s| s.enabled) {
            let Some(action) = step.action() else {
                continue;
            };
            if action.kind() == AutomationStepKind::Redact && sent_off {
                issues.push(AutomationChainIssue {
                    step_id: step.id,
                    reason: AutomationChainIssueReason::RedactAfterNetwork,
                });
            }
            if AutomationTrust::tier(action) != AutomationTrustTier::Local
                && action.kind() != AutomationStepKind::Translate
            {
                sent_off = true;
            }
        }
        issues
    }

    fn analyze(
        steps: &[AutomationStep],
        initial: Paths,
        chain: &[Uuid],
        checks: &AutomationValidationChecks<'_>,
    ) -> Analysis {
        let mut analysis = Analysis {
            issues: Vec::new(),
            exits: Paths::new(),
        };
        let mut incoming: Vec<Paths> = vec![Paths::new(); steps.len() + 1];
        incoming[0] = initial;

        let mut add_issue = |issue: AutomationChainIssue| {
            if !analysis.issues.contains(&issue) {
                analysis.issues.push(issue);
            }
        };

        for (index, step) in steps.iter().enumerate() {
            let paths = incoming[index].clone();
            if paths.is_empty() {
                continue;
            }
            if !step.enabled {
                incoming[index + 1].extend(paths);
                continue;
            }
            let Some(action) = step.action() else {
                incoming[index + 1].extend(paths);
                continue;
            };

            if let Some(field) = Self::missing_field(action, checks) {
                add_issue(AutomationChainIssue {
                    step_id: step.id,
                    reason: AutomationChainIssueReason::MissingConfig(field),
                });
            }

            match action {
                AutomationStepAction::Condition(cfg) => {
                    incoming[index + 1].extend(paths.clone());
                    match cfg.otherwise {
                        AutomationConditionOtherwise::Stop => {
                            analysis.exits.extend(paths);
                        }
                        AutomationConditionOtherwise::Skip(count) => {
                            let mut target = index + 1 + count;
                            if target > steps.len() {
                                add_issue(AutomationChainIssue {
                                    step_id: step.id,
                                    reason: AutomationChainIssueReason::MissingConfig(
                                        AutomationMissingField::SkipRange,
                                    ),
                                });
                                target = steps.len();
                            }
                            incoming[target].extend(paths);
                        }
                    }
                }

                AutomationStepAction::Stop => {
                    analysis.exits.extend(paths);
                }

                AutomationStepAction::RunAutomation(cfg) => {
                    let Some(target_id) = cfg.automation_id else {
                        incoming[index + 1].extend(paths);
                        continue;
                    };
                    if let Some(target) = (checks.automation_lookup)(target_id)
                        && !target.enabled
                    {
                        add_issue(AutomationChainIssue {
                            step_id: step.id,
                            reason: AutomationChainIssueReason::MissingConfig(
                                AutomationMissingField::Automation,
                            ),
                        });
                    }
                    let (nested_issues, nested_exits) =
                        Self::nested_exits(target_id, step.id, &paths, chain, checks);
                    for issue in nested_issues {
                        add_issue(issue);
                    }
                    incoming[index + 1].extend(nested_exits.unwrap_or(paths));
                }

                AutomationStepAction::Ask(cfg) => {
                    for choice in &cfg.choices {
                        match choice {
                            AutomationAskChoice::ContinueRun => {
                                incoming[index + 1].extend(paths.clone());
                            }
                            AutomationAskChoice::StopRun => {
                                analysis.exits.extend(paths.clone());
                            }
                            AutomationAskChoice::Automation(target_id) => {
                                let (nested_issues, nested_exits) =
                                    Self::nested_exits(*target_id, step.id, &paths, chain, checks);
                                for issue in nested_issues {
                                    add_issue(issue);
                                }
                                analysis
                                    .exits
                                    .extend(nested_exits.unwrap_or_else(|| paths.clone()));
                            }
                        }
                    }
                }

                _ => {
                    let accepted = step_accepts(action);
                    let mut next = Paths::new();
                    for kinds in paths {
                        if accepted.is_disjoint(&kinds) {
                            add_issue(AutomationChainIssue {
                                step_id: step.id,
                                reason: AutomationChainIssueReason::Needs(accepted.clone()),
                            });
                            next.insert(kinds);
                        } else {
                            next.insert(step_produces(action, &kinds));
                        }
                    }
                    incoming[index + 1].extend(next);
                }
            }
        }

        if let Some(end_paths) = incoming.last() {
            analysis.exits.extend(end_paths.iter().cloned());
        }
        analysis
    }

    fn nested_exits(
        target_id: Uuid,
        step_id: Uuid,
        paths: &Paths,
        chain: &[Uuid],
        checks: &AutomationValidationChecks<'_>,
    ) -> (Vec<AutomationChainIssue>, Option<Paths>) {
        let Some(target) = (checks.automation_lookup)(target_id) else {
            return (
                vec![AutomationChainIssue {
                    step_id,
                    reason: AutomationChainIssueReason::MissingConfig(
                        AutomationMissingField::Automation,
                    ),
                }],
                None,
            );
        };
        if chain.contains(&target_id) || chain.len() > AutomationControlLimits::MAX_DEPTH {
            return (
                vec![AutomationChainIssue {
                    step_id,
                    reason: AutomationChainIssueReason::Recursion,
                }],
                None,
            );
        }
        let mut next_chain = chain.to_vec();
        next_chain.push(target_id);
        let nested = Self::analyze(&target.migrated().steps, paths.clone(), &next_chain, checks);
        let mut issues = Vec::new();
        if nested
            .issues
            .iter()
            .any(|i| i.reason == AutomationChainIssueReason::Recursion)
        {
            issues.push(AutomationChainIssue {
                step_id,
                reason: AutomationChainIssueReason::Recursion,
            });
        } else if nested.issues.iter().any(AutomationChainIssue::blocks_run) {
            issues.push(AutomationChainIssue {
                step_id,
                reason: AutomationChainIssueReason::TargetCannotRun,
            });
        }
        (issues, Some(nested.exits))
    }

    fn missing_field(
        action: &AutomationStepAction,
        checks: &AutomationValidationChecks<'_>,
    ) -> Option<AutomationMissingField> {
        match action {
            AutomationStepAction::SaveToFolder(cfg) => {
                if cfg.folder.is_none() {
                    Some(AutomationMissingField::Folder)
                } else {
                    None
                }
            }
            AutomationStepAction::CopyLink(tpl) => {
                if tpl.style == AutomationLinkStyle::Custom && tpl.custom.trim().is_empty() {
                    Some(AutomationMissingField::Template)
                } else {
                    None
                }
            }
            AutomationStepAction::CopyText(tpl) => {
                if tpl.template.trim().is_empty() {
                    Some(AutomationMissingField::Template)
                } else {
                    None
                }
            }
            AutomationStepAction::ApplyCanvasPreset(cfg) => {
                if let Some(id) = cfg.preset_id
                    && !(checks.canvas_preset_exists)(id)
                {
                    Some(AutomationMissingField::CanvasPreset)
                } else {
                    None
                }
            }
            AutomationStepAction::Convert(cfg) => match &cfg.optimize_preset {
                Some(name) if snapshotty_media::find_optimize_preset(name).is_none() => {
                    Some(AutomationMissingField::OptimizePreset)
                }
                _ => None,
            },
            AutomationStepAction::Upload(cfg) => {
                if let AutomationUploadDestination::CustomUploader(id) = cfg.destination
                    && !(checks.uploader_exists)(id)
                {
                    Some(AutomationMissingField::Uploader)
                } else {
                    None
                }
            }
            AutomationStepAction::Webhook(cfg) => {
                if !AutomationWebhookPolicy::is_acceptable_template(&cfg.url) {
                    return Some(AutomationMissingField::WebhookUrl);
                }
                let mut templates = vec![cfg.url.as_str(), cfg.json_template.as_str()];
                for h in &cfg.headers {
                    templates.push(h.value.as_str());
                }
                for f in &cfg.fields {
                    templates.push(f.value.as_str());
                }
                for tpl in templates {
                    for secret_name in AutomationSecretStore::references(tpl) {
                        if !(checks.secret_exists)(&secret_name) {
                            return Some(AutomationMissingField::Secret(secret_name));
                        }
                    }
                }
                None
            }
            AutomationStepAction::RunScript(cfg) => {
                if cfg.script.trim().is_empty() {
                    Some(AutomationMissingField::Script)
                } else {
                    None
                }
            }
            AutomationStepAction::RunShortcut(cfg) => {
                if cfg.trimmed_name().is_empty() {
                    Some(AutomationMissingField::Shortcut)
                } else {
                    None
                }
            }
            AutomationStepAction::OpenInApp(cfg) => {
                if cfg.trimmed_bundle_id().is_empty() {
                    Some(AutomationMissingField::App)
                } else {
                    None
                }
            }
            AutomationStepAction::Condition(cfg) => {
                if cfg.predicates.iter().any(|p| p.is_incomplete()) {
                    Some(AutomationMissingField::Condition)
                } else {
                    None
                }
            }
            AutomationStepAction::RunAutomation(cfg) => {
                if cfg.automation_id.is_none() {
                    Some(AutomationMissingField::Automation)
                } else {
                    None
                }
            }
            AutomationStepAction::Ask(cfg) => {
                if cfg.choices.is_empty() {
                    Some(AutomationMissingField::Choices)
                } else if cfg
                    .referenced_automation_ids()
                    .into_iter()
                    .any(|id| (checks.automation_lookup)(id).is_none())
                {
                    Some(AutomationMissingField::Automation)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}
