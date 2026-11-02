pub mod en;
pub mod fr;

use serde::{Deserialize, Serialize};
use std::env;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    Fr,
    En,
}

impl Language {
    pub fn all() -> &'static [Language] {
        &[Language::Fr, Language::En]
    }

    pub fn code(&self) -> &'static str {
        match self {
            Language::Fr => "fr",
            Language::En => "en",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Language::Fr => "Français",
            Language::En => "English (US)",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        let clean = code.trim().to_lowercase();
        if clean.starts_with("fr") {
            Some(Language::Fr)
        } else if clean.starts_with("en") {
            Some(Language::En)
        } else {
            None
        }
    }

    pub fn detect_system() -> Self {
        for var in &["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = env::var(var) {
                if let Some(lang) = Self::from_code(&val) {
                    return lang;
                }
            }
        }
        // Fallback default
        Language::Fr
    }

    pub fn t(&self, key: I18nKey) -> &'static str {
        match self {
            Language::Fr => fr::translate(key),
            Language::En => en::translate(key),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum I18nKey {
    // Config Modal
    ConfigModalTitle,
    ConfigFieldProvider,
    ConfigFieldAutoApprove,
    ConfigFieldTheme,
    ConfigFieldVoice,
    ConfigVoiceEnabled,
    ConfigVoiceDisabled,
    ConfigFieldModel,
    ConfigFieldReasoning,
    ConfigFieldApiUrl,
    ConfigFieldApiKey,
    ConfigButtonSave,
    ConfigNavNavigate,
    ConfigNavValidateOrOpen,
    ConfigNavClose,
    ConfigPlaceholderSelectModel,
    ConfigPlaceholderDefaultUrl,
    ConfigPlaceholderNoKeyRequired,
    ConfigDropdownTitle,
    ConfigDropdownAddTitle,
    ConfigDropdownEditTitle,
    ConfigDropdownConfirm,
    ConfigDropdownCancel,
    ConfigDropdownActionAdd,
    ConfigDropdownActionEdit,
    ConfigDropdownActionDelete,
    ConfigDropdownTagActive,
    ConfigActionUpdatePricing,
    ConfigActionRefreshModels,
    ConfigRefreshInProgress,
    ConfigRefreshSuccess,
    ConfigRefreshFailed,
    ConfigRefreshMissingKey,
    PricingUpdateSuccess,
    PricingUpdateFailed,

    // Help Modal
    HelpModalTitle,
    HelpSectionNavigation,
    HelpSectionAgent,
    HelpSectionSessions,
    HelpSectionGeneral,
    HelpKeyShift,
    HelpKeyCtrl,
    HelpKeyAlt,
    HelpKeyTab,
    HelpKeySpace,
    HelpKeyOr,
    HelpKeyMouseClick,
    HelpKeyScroll,
    HelpKeyDrag,
    HelpKeyClose,
    HelpDescToggleFocus,
    HelpDescMouseClick,
    HelpDescScroll,
    HelpDescResizePanels,
    HelpDescToggleOrientation,
    HelpDescSwapPanels,
    HelpDescVoiceSegment,
    HelpDescVoiceContinuous,
    HelpDescConfigModal,
    HelpDescSessionModal,
    HelpDescNewSession,
    HelpDescAutoApprove,
    HelpDescBookmarksModal,
    HelpDescExportSession,
    HelpDescMcpModal,
    HelpDescSkillsModal,
    HelpDescChatSearch,
    HelpDescDiagnoseError,
    HelpDescNewTab,
    HelpDescCloseTab,
    HelpDescNextTab,
    HelpDescPrevTab,
    FooterApprovalLabel,
    FooterVoiceLabel,
    HelpDescToggleHelp,
    HelpDescQuit,
    HelpDescCloseModal,
    HelpFooterPromptPrefix,
    HelpFooterPromptMiddle,
    HelpFooterPromptSuffix,
    HelpFooterScroll,

    // Help Modal Slash Commands
    HelpSectionSlashCommands,
    HelpKeySlashSsh,
    HelpKeySlashExport,
    HelpKeySlashSearch,
    HelpKeySlashRename,
    HelpKeySlashApprove,
    HelpKeySlashTab,
    HelpDescSlashHelp,
    HelpDescSlashSkills,
    HelpDescSlashBookmarks,
    HelpDescSlashExport,
    HelpDescSlashSearch,
    HelpDescSlashNextPrevTab,
    HelpDescSlashRename,
    HelpDescSlashApprove,
    HelpDescSlashVoice,
    HelpDescSlashTab,

    // Sessions Modal
    SessionModalTitle,
    // SSH reconnect modal
    SshReconnectTitle,
    SshReconnectBody,
    SshReconnectConfirm,
    SshReconnectLater,
    SessionHeaderTitle,
    SessionHeaderModel,
    SessionHeaderMessages,
    SessionHeaderTokens,
    SessionHeaderDate,
    SessionTagActive,
    SessionActionLoad,
    SessionActionNew,
    SessionActionCompact,
    SessionActionDelete,
    SessionActionClose,
    SessionEmptyList,
    SessionConfirmDelete,

    // Chat Panel & UI
    ChatHeaderTitle,
    TerminalHeaderTitle,
    ChatInputPlaceholder,
    ChatThinking,
    ChatThoughtCompleted,
    ChatThoughtStreaming,
    ChatWelcomeTitle,
    ChatWelcomeSubtitle,
    ChatPinnedPromptPrefix,
    ChatPinnedCommandPrefix,

    // SSH & Host Management
    SshDetected,
    SshProfileLoaded,
    SshScanPrompt,
    SshScanSuccess,
    SshScanFailed,
    SshLocalRestored,
    HelpDescScanHost,
    TabRenameTitle,
    TabRenamePrompt,
    TabRenameHelp,
    HelpDescRenameTab,

    // Layout / split toasts
    ToastLayoutHorizontal,
    ToastLayoutVertical,
    ToastLayoutVerticalSwapped,
    ToastLayoutHorizontalSwapped,

    // Local voice input
    VoiceDisabledHint,
    VoiceRecordingToast,
    VoiceTranscribingToast,
    VoiceTranscribedHint,
    VoiceError,
    VoiceContinuousOnToast,
    VoiceContinuousOffToast,
    VoiceBadgeRecording,
    VoiceBadgeTranscribing,

    // Agent System Prompts
    AgentLanguageInstruction,

    // Safety & Auto-Approve
    AutoApproveMaxConsecutiveReached,

    // Skills Management Modal
    SkillsModalTitle,
    SkillsModeAuto,
    SkillsModeManual,
    SkillsModeHelp,
    SkillsStateAuto,
    SkillsStateEnabled,
    SkillsStateDisabled,
    SkillsSourceBuiltin,
    SkillsSourceGlobal,
    SkillsSourceProject,
    SkillsHelpToggleState,
    SkillsHelpToggleMode,
    SkillsHelpNew,
    SkillsHelpScroll,
    SkillsHelpClose,
    SkillsDetailTriggers,
    SkillsDetailDescription,
    SkillsDetailDirectives,
    SkillsEmptyList,
    SkillsNewModalTitle,
    SkillsNewPromptId,
    SkillsCreatedSuccess,
    SkillsTypeLabel,
    SkillsNewModalHint,

    // Modal save toasts & slash commands
    ToastConfigSaved,
    ToastSkillsSaved,
    ToastMcpSaved,
    ToastBookmarksSaved,
    ToastTabRenamed,
    ToastUnknownSlashCommand,
    ToastPressCtrlCAgainToQuit,
    ToastNoCommandProposed,
    ToastNoCodeBlockFound,

    // Terminal dimension warning
    TerminalTooSmall,

    // Command card & snippet actions
    CommandCardActionExecute,
    CommandCardActionCopy,
    CommandCardKeySingleExecute,
    CodeSnippetActionCopy,
    ToastMultipleCommandsChoose,

    // Help Modal
    HelpDescExecuteCommand,
    HelpDescCopyCommand,
    HelpDescCopyCodeBlock,
}

pub fn t(key: I18nKey, lang: Language) -> &'static str {
    lang.t(key)
}
