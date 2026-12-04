//! Compile-time embedded Hand definitions.

use crate::{parse_hand_toml, HandDefinition, HandError};

/// Returns all bundled hand definitions as (id, HAND.toml content, SKILL.md content).
pub fn bundled_hands() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        (
            "clip",
            include_str!("../bundled/clip/HAND.toml"),
            include_str!("../bundled/clip/SKILL.md"),
        ),
        (
            "lead",
            include_str!("../bundled/lead/HAND.toml"),
            include_str!("../bundled/lead/SKILL.md"),
        ),
        (
            "collector",
            include_str!("../bundled/collector/HAND.toml"),
            include_str!("../bundled/collector/SKILL.md"),
        ),
        (
            "predictor",
            include_str!("../bundled/predictor/HAND.toml"),
            include_str!("../bundled/predictor/SKILL.md"),
        ),
        (
            "researcher",
            include_str!("../bundled/researcher/HAND.toml"),
            include_str!("../bundled/researcher/SKILL.md"),
        ),
        (
            "twitter",
            include_str!("../bundled/twitter/HAND.toml"),
            include_str!("../bundled/twitter/SKILL.md"),
        ),
        (
            "browser",
            include_str!("../bundled/browser/HAND.toml"),
            include_str!("../bundled/browser/SKILL.md"),
        ),
        (
            "trader",
            include_str!("../bundled/trader/HAND.toml"),
            include_str!("../bundled/trader/SKILL.md"),
        ),
        (
            "infisical-sync",
            include_str!("../bundled/infisical-sync/HAND.toml"),
            include_str!("../bundled/infisical-sync/SKILL.md"),
        ),
        (
            "pr-reviewer",
            include_str!("../bundled/pr-reviewer/HAND.toml"),
            include_str!("../bundled/pr-reviewer/SKILL.md"),
        ),
    ]
}

/// Parse a bundled HAND.toml into a HandDefinition with its skill content attached.
pub fn parse_bundled(
    _id: &str,
    toml_content: &str,
    skill_content: &str,
) -> Result<HandDefinition, HandError> {
    let mut def: HandDefinition =
        parse_hand_toml(toml_content).map_err(|e| HandError::TomlParse(e.to_string()))?;
    if !skill_content.is_empty() {
        def.skill_content = Some(skill_content.to_string());
    }
    Ok(def)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_hands_not_empty() {
        let hands = bundled_hands();
        assert!(!hands.is_empty());
        assert_eq!(hands[0].0, "clip");
    }

    #[test]
    fn bundled_hands_count() {
        let hands = bundled_hands();
        assert_eq!(hands.len(), 10);
    }

    #[test]
    fn parse_clip_hand() {
        let hands = bundled_hands();
        let (id, toml_content, skill_content) = hands[0];
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "clip");
        assert_eq!(def.name, "Clip Hand");
        assert_eq!(def.category, crate::HandCategory::Content);
        assert!(def.skill_content.is_some());
        assert!(!def.requires.is_empty());
        assert!(!def.tools.is_empty());
        assert!(!def.agent.system_prompt.is_empty());
        assert!(!def.dashboard.metrics.is_empty());
    }

    #[test]
    fn parse_lead_hand() {
        let (id, toml_content, skill_content) = bundled_hands()
            .into_iter()
            .find(|(id, _, _)| *id == "lead")
            .unwrap();
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "lead");
        assert_eq!(def.name, "Lead Hand");
        assert_eq!(def.category, crate::HandCategory::Data);
        assert!(def.skill_content.is_some());
        assert!(def.requires.is_empty());
        assert!(!def.tools.is_empty());
        assert!(!def.settings.is_empty());
        assert!(!def.dashboard.metrics.is_empty());
        assert!(def.agent.temperature < 0.5);
    }

    #[test]
    fn parse_collector_hand() {
        let (id, toml_content, skill_content) = bundled_hands()
            .into_iter()
            .find(|(id, _, _)| *id == "collector")
            .unwrap();
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "collector");
        assert_eq!(def.name, "Collector Hand");
        assert_eq!(def.category, crate::HandCategory::Data);
        assert!(def.skill_content.is_some());
        assert!(def.requires.is_empty());
        assert!(def.tools.contains(&"event_publish".to_string()));
        assert!(!def.settings.is_empty());
        assert!(!def.dashboard.metrics.is_empty());
    }

    #[test]
    fn parse_predictor_hand() {
        let (id, toml_content, skill_content) = bundled_hands()
            .into_iter()
            .find(|(id, _, _)| *id == "predictor")
            .unwrap();
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "predictor");
        assert_eq!(def.name, "Predictor Hand");
        assert_eq!(def.category, crate::HandCategory::Data);
        assert!(def.skill_content.is_some());
        assert!(def.requires.is_empty());
        assert!(!def.settings.is_empty());
        assert!(!def.dashboard.metrics.is_empty());
        assert!((def.agent.temperature - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn parse_researcher_hand() {
        let (id, toml_content, skill_content) = bundled_hands()
            .into_iter()
            .find(|(id, _, _)| *id == "researcher")
            .unwrap();
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "researcher");
        assert_eq!(def.name, "Researcher Hand");
        assert_eq!(def.category, crate::HandCategory::Productivity);
        assert!(def.skill_content.is_some());
        assert!(def.requires.is_empty());
        assert!(def.tools.contains(&"event_publish".to_string()));
        assert!(!def.settings.is_empty());
        assert!(!def.dashboard.metrics.is_empty());
        assert_eq!(def.agent.max_iterations, Some(25));
    }

    #[test]
    fn parse_twitter_hand() {
        let (id, toml_content, skill_content) = bundled_hands()
            .into_iter()
            .find(|(id, _, _)| *id == "twitter")
            .unwrap();
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "twitter");
        assert_eq!(def.name, "Twitter Hand");
        assert_eq!(def.category, crate::HandCategory::Communication);
        assert!(def.skill_content.is_some());
        assert!(!def.requires.is_empty()); // requires TWITTER_BEARER_TOKEN
        assert!(!def.settings.is_empty());
        assert!(!def.dashboard.metrics.is_empty());
        assert!((def.agent.temperature - 0.7).abs() < f32::EPSILON);
    }

    #[test]
    fn parse_browser_hand() {
        let (id, toml_content, skill_content) = bundled_hands()
            .into_iter()
            .find(|(id, _, _)| *id == "browser")
            .unwrap();
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "browser");
        assert_eq!(def.name, "Browser Hand");
        assert_eq!(def.category, crate::HandCategory::Productivity);
        assert!(def.skill_content.is_some());
        assert!(!def.requires.is_empty()); // requires python3 + chromium
        assert_eq!(def.requires.len(), 2);
        assert!(def.tools.contains(&"browser_navigate".to_string()));
        assert!(def.tools.contains(&"browser_click".to_string()));
        assert!(def.tools.contains(&"browser_type".to_string()));
        assert!(def.tools.contains(&"browser_screenshot".to_string()));
        assert!(def.tools.contains(&"browser_read_page".to_string()));
        assert!(def.tools.contains(&"browser_close".to_string()));
        assert!(!def.settings.is_empty());
        assert!(!def.dashboard.metrics.is_empty());
        assert!((def.agent.temperature - 0.3).abs() < f32::EPSILON);
        assert_eq!(def.agent.max_iterations, Some(60));
    }

    #[test]
    fn parse_trader_hand() {
        let (id, toml_content, skill_content) = bundled_hands()
            .into_iter()
            .find(|(id, _, _)| *id == "trader")
            .unwrap();
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "trader");
        assert_eq!(def.name, "Trading Hand");
        assert_eq!(def.category, crate::HandCategory::Data);
        assert!(def.skill_content.is_some());
        assert!(def.requires.is_empty()); // no hard requirements
        assert!(!def.tools.is_empty());
        assert!(def.tools.contains(&"event_publish".to_string()));
        assert!(!def.settings.is_empty());
        assert!(!def.dashboard.metrics.is_empty());
        assert!((def.agent.temperature - 0.3).abs() < f32::EPSILON);
        assert_eq!(def.agent.max_iterations, Some(80));
    }

    #[test]
    fn all_bundled_hands_parse() {
        for (id, toml_content, skill_content) in bundled_hands() {
            let def = parse_bundled(id, toml_content, skill_content)
                .unwrap_or_else(|e| panic!("Failed to parse hand '{}': {}", id, e));
            assert_eq!(def.id, id);
            assert!(!def.name.is_empty());
            assert!(!def.tools.is_empty());
            assert!(!def.agent.system_prompt.is_empty());
            assert!(def.skill_content.is_some());
        }
    }

    #[test]
    fn all_einstein_hands_have_schedules() {
        let einstein_ids = [
            "lead",
            "collector",
            "predictor",
            "researcher",
            "twitter",
            "trader",
        ];
        for (id, toml_content, skill_content) in bundled_hands() {
            if einstein_ids.contains(&id) {
                let def = parse_bundled(id, toml_content, skill_content).unwrap();
                assert!(
                    def.tools.contains(&"schedule_create".to_string()),
                    "Einstein hand '{}' must have schedule_create tool",
                    id
                );
                assert!(
                    def.tools.contains(&"schedule_list".to_string()),
                    "Einstein hand '{}' must have schedule_list tool",
                    id
                );
                assert!(
                    def.tools.contains(&"schedule_delete".to_string()),
                    "Einstein hand '{}' must have schedule_delete tool",
                    id
                );
            }
        }
    }

    #[test]
    fn all_einstein_hands_have_memory() {
        let einstein_ids = [
            "lead",
            "collector",
            "predictor",
            "researcher",
            "twitter",
            "trader",
        ];
        for (id, toml_content, skill_content) in bundled_hands() {
            if einstein_ids.contains(&id) {
                let def = parse_bundled(id, toml_content, skill_content).unwrap();
                assert!(
                    def.tools.contains(&"memory_store".to_string()),
                    "Einstein hand '{}' must have memory_store tool",
                    id
                );
                assert!(
                    def.tools.contains(&"memory_recall".to_string()),
                    "Einstein hand '{}' must have memory_recall tool",
                    id
                );
            }
        }
    }

    #[test]
    fn parse_infisical_sync_hand() {
        let (id, toml_content, skill_content) = bundled_hands()
            .into_iter()
            .find(|(id, _, _)| *id == "infisical-sync")
            .expect("infisical-sync hand must be in bundled_hands()");
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "infisical-sync");
        assert_eq!(def.name, "Infisical Sync Hand");
        assert_eq!(def.category, crate::HandCategory::Security);
        assert!(def.skill_content.is_some());
        // Required env vars
        assert!(
            !def.requires.is_empty(),
            "infisical-sync must declare env var requirements"
        );
        let req_keys: Vec<&str> = def.requires.iter().map(|r| r.key.as_str()).collect();
        assert!(
            req_keys.contains(&"INFISICAL_URL"),
            "must require INFISICAL_URL"
        );
        assert!(
            req_keys.contains(&"INFISICAL_CLIENT_ID"),
            "must require INFISICAL_CLIENT_ID"
        );
        assert!(
            req_keys.contains(&"INFISICAL_CLIENT_SECRET"),
            "must require INFISICAL_CLIENT_SECRET"
        );
        // Einstein scheduling tools
        assert!(
            def.tools.contains(&"schedule_create".to_string()),
            "must have schedule_create"
        );
        assert!(
            def.tools.contains(&"schedule_list".to_string()),
            "must have schedule_list"
        );
        assert!(
            def.tools.contains(&"schedule_delete".to_string()),
            "must have schedule_delete"
        );
        // Memory tools
        assert!(
            def.tools.contains(&"memory_store".to_string()),
            "must have memory_store"
        );
        assert!(
            def.tools.contains(&"memory_recall".to_string()),
            "must have memory_recall"
        );
        // Knowledge graph tools
        assert!(
            def.tools.contains(&"knowledge_add_entity".to_string()),
            "must have knowledge_add_entity"
        );
        assert!(
            def.tools.contains(&"knowledge_add_relation".to_string()),
            "must have knowledge_add_relation"
        );
        assert!(
            def.tools.contains(&"knowledge_query".to_string()),
            "must have knowledge_query"
        );
        // Event bus
        assert!(
            def.tools.contains(&"event_publish".to_string()),
            "must have event_publish"
        );
        // Infisical-specific tools
        assert!(
            def.tools.contains(&"shell_exec".to_string()),
            "must have shell_exec"
        );
        assert!(
            def.tools.contains(&"vault_set".to_string()),
            "must have vault_set"
        );
        assert!(
            def.tools.contains(&"vault_get".to_string()),
            "must have vault_get"
        );
        assert!(
            def.tools.contains(&"vault_list".to_string()),
            "must have vault_list"
        );
        assert!(
            def.tools.contains(&"vault_delete".to_string()),
            "must have vault_delete"
        );
        // Dashboard
        assert!(
            !def.dashboard.metrics.is_empty(),
            "must have dashboard metrics"
        );
        let metric_keys: Vec<&str> = def
            .dashboard
            .metrics
            .iter()
            .map(|m| m.memory_key.as_str())
            .collect();
        assert!(
            metric_keys.contains(&"infisical_sync_secrets_count"),
            "must have secrets_count metric"
        );
        assert!(
            metric_keys.contains(&"infisical_sync_last_sync"),
            "must have last_sync metric"
        );
        // Agent config
        assert!(
            !def.agent.system_prompt.is_empty(),
            "must have system_prompt"
        );
        assert!(
            def.agent.temperature < 0.2,
            "security hand should use low temperature"
        );
    }

    #[test]
    fn parse_pr_reviewer_hand() {
        let (id, toml_content, skill_content) = bundled_hands()
            .into_iter()
            .find(|(id, _, _)| *id == "pr-reviewer")
            .expect("pr-reviewer hand must be in bundled_hands()");
        let def = parse_bundled(id, toml_content, skill_content).unwrap();
        assert_eq!(def.id, "pr-reviewer");
        assert_eq!(def.category, crate::HandCategory::Development);
        assert!(def.skill_content.is_some());
        // Explicit `skills = []` = no skills
        assert_eq!(
            def.skills,
            Some(vec![]),
            "pr-reviewer must declare skills = []"
        );

        // Requirements
        let has_binary = |bin: &str| {
            def.requires.iter().any(|r| {
                matches!(r.requirement_type, crate::RequirementType::Binary) && r.check_value == bin
            })
        };
        assert!(has_binary("gh"), "must require gh binary");
        assert!(has_binary("git"), "must require git binary");
        assert!(
            def.requires
                .iter()
                .any(|r| r.key == "GH_TOKEN" && r.check_value == "GH_TOKEN"),
            "must require GH_TOKEN"
        );
        assert!(
            def.requires.iter().any(|r| {
                r.key == "GH_NOTIFY_TOKEN"
                    && r.check_value == "GH_NOTIFY_TOKEN"
                    && matches!(r.requirement_type, crate::RequirementType::ApiKey)
            }),
            "must require GH_NOTIFY_TOKEN"
        );

        // Watches: checked on the raw TOML so the test does not depend on
        // the HandDefinition struct.
        let raw: toml::Value = toml::from_str(toml_content).unwrap();
        let watches = raw
            .get("watches")
            .and_then(|w| w.as_array())
            .expect("must declare [[watches]]");
        assert_eq!(watches.len(), 1, "must have exactly one watch");
        let watch = &watches[0];
        assert_eq!(watch["name"].as_str(), Some("github-notifications"));
        assert_eq!(watch["every_secs"].as_integer(), Some(60));
        assert_eq!(watch["fresh_session"].as_bool(), Some(true));
        assert_eq!(watch["wake_on_first"].as_bool(), Some(false));
        let env: Vec<&str> = watch["env"]
            .as_array()
            .expect("watch must have env")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(env, vec!["GH_TOKEN=GH_NOTIFY_TOKEN"]);
        assert!(watch["message"]
            .as_str()
            .is_some_and(|m| m.contains("{{items}}")));
        let source = &watch["source"];
        assert_eq!(source["type"].as_str(), Some("command"));
        let argv: Vec<&str> = source["argv"]
            .as_array()
            .expect("command source must have argv")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(argv.len(), 5);
        assert_eq!(argv[..4], ["gh", "api", "notifications", "--jq"]);
        assert!(argv[4].starts_with("[.[] | select(.subject.type==\"PullRequest\""));
        // The typed field parses the same watch.
        assert_eq!(def.watches.len(), 1);
        assert_eq!(def.watches[0].name, "github-notifications");
        assert_eq!(def.watches[0].env, vec!["GH_TOKEN=GH_NOTIFY_TOKEN"]);

        // Settings
        assert!(
            !def.settings
                .iter()
                .any(|s| s.key == "poll_interval_minutes"),
            "poll_interval_minutes was replaced by the notifications probe"
        );
        let repo = def
            .settings
            .iter()
            .find(|s| s.key == "repo_filter")
            .expect("must have repo filter setting");
        assert_eq!(repo.setting_type, crate::HandSettingType::Text);
        let max_age = def
            .settings
            .iter()
            .find(|s| s.key == "max_trigger_age_hours")
            .expect("must have max trigger age setting");
        assert_eq!(max_age.setting_type, crate::HandSettingType::Select);
        assert_eq!(max_age.default, "24");
        let opts: Vec<&str> = max_age.options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(opts, vec!["0", "6", "12", "24", "48", "72", "168"]);

        // Tools
        for tool in [
            "shell_exec",
            "file_read",
            "file_write",
            "cron_list",
            "cron_cancel",
            "memory_store",
            "record_append",
            "record_query",
        ] {
            assert!(def.tools.iter().any(|t| t == tool), "must have tool {tool}");
        }
        assert!(
            !def.tools.iter().any(|t| t == "schedule_create"),
            "must NOT have schedule_create"
        );

        // Dashboard
        assert_eq!(
            def.dashboard.metrics.len(),
            6,
            "must have 6 dashboard metrics"
        );

        // Agent config
        assert!(!def.agent.system_prompt.trim().is_empty());
    }

    #[test]
    fn all_einstein_hands_have_knowledge_graph() {
        let einstein_ids = [
            "lead",
            "collector",
            "predictor",
            "researcher",
            "twitter",
            "trader",
        ];
        for (id, toml_content, skill_content) in bundled_hands() {
            if einstein_ids.contains(&id) {
                let def = parse_bundled(id, toml_content, skill_content).unwrap();
                assert!(
                    def.tools.contains(&"knowledge_add_entity".to_string()),
                    "Einstein hand '{}' must have knowledge_add_entity tool",
                    id
                );
                assert!(
                    def.tools.contains(&"knowledge_add_relation".to_string()),
                    "Einstein hand '{}' must have knowledge_add_relation tool",
                    id
                );
                assert!(
                    def.tools.contains(&"knowledge_query".to_string()),
                    "Einstein hand '{}' must have knowledge_query tool",
                    id
                );
            }
        }
    }
}
