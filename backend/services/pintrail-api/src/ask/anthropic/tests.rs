use super::*;
use crate::ask::{answer_from_sources, AnswerStatus};
use axum::http::HeaderMap;
use axum::{routing::post, Json, Router};
use serde_json::Value;
use uuid::Uuid;

async fn mock_messages(headers: HeaderMap, Json(payload): Json<Value>) -> Json<Value> {
    assert_eq!(headers["x-api-key"], "test-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(payload["model"], MODEL);
    assert_eq!(payload["output_config"]["format"]["type"], "json_schema");
    let prompt: Value =
        serde_json::from_str(payload["messages"][0]["content"].as_str().unwrap()).unwrap();
    if prompt["question"] == "What construction type does the Olver case study list?" {
        assert_eq!(
            prompt["sources"],
            json!([{"source":1,"name":"Olver Design Building",
                    "description":"CONSTRUCTION TYPE: IV", "pdf_page":2}])
        );
        return Json(
            json!({"type":"message","stop_reason":"end_turn","content":[{
                "type":"text","text":json!({"status":"answered","answer":"Type IV.",
                    "evidence":[{"source":1,"quote":"CONSTRUCTION TYPE: IV"}]}).to_string()
            }]}),
        );
    }
    if prompt["question"] == "Where does the runoff go?" {
        assert_eq!(
            prompt["sources"],
            json!([{"source":1,"name":"Campus sign",
                    "description":"Roof runoff goes into the rain garden.", "image_caption":true}])
        );
        return Json(
            json!({"type":"message","stop_reason":"end_turn","content":[{
                "type":"text","text":json!({"status":"answered","answer":"Into the rain garden.",
                    "evidence":[{"source":1,"quote":"Roof runoff goes into the rain garden."}]}).to_string()
            }]}),
        );
    }
    if prompt["question"] == "What pump is at Alder Gate?" {
        assert_eq!(
            prompt["sources"],
            json!([{"source":1,"name":"Demo Alder Gate",
                    "description":"The station has a floor pump with a pressure gauge.", "text_note":true}])
        );
        return Json(
            json!({"type":"message","stop_reason":"end_turn","content":[{
                "type":"text","text":json!({"status":"answered","answer":"A floor pump with a pressure gauge.",
                    "evidence":[{"source":1,"quote":"a floor pump with a pressure gauge."}]}).to_string()
            }]}),
        );
    }
    assert_eq!(
        prompt["sources"],
        json!([
        {"source":1,"name":"Durfee","description":"Durfee has an indoor rainforest room. The greenhouse complex opened in 1867."},
            {"source":2,"name":"Research greenhouse","description":"The greenhouse supports plant research."}
        ])
    );
    let output = match prompt["question"].as_str().unwrap() {
        "unsupported" => json!({"status":"insufficient_evidence","answer":"","evidence":[]}),
        "forged quote" => {
            json!({"status":"answered","answer":"It is open all night.","evidence":[{"source":1,"quote":"Durfee is open all night."}]})
        }
        "wrong source" => {
            json!({"status":"answered","answer":"There is a rainforest room.","evidence":[{"source":3,"quote":"Durfee has an indoor rainforest room."}]})
        }
        _ => {
            json!({"status":"answered","answer":"Durfee has a rainforest room, while the other greenhouse supports research.","evidence":[
                {"source":1,"quote":"Durfee has an indoor rainforest room."},
            {"source":1,"quote":"The greenhouse complex opened in 1867."},
                {"source":2,"quote":"The greenhouse supports plant research."}
            ]})
        }
    };
    Json(
        json!({"type":"message","stop_reason":"end_turn","content":[{"type":"text","text":output.to_string()}],"usage":{"input_tokens":100,"output_tokens":50}}),
    )
}

#[tokio::test]
async fn messages_format_and_citation_checks_work_over_http() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/v1/messages", post(mock_messages)),
        )
        .await
        .unwrap();
    });
    let mut provider = Anthropic::new(&endpoint, "test-key", MODEL).unwrap();
    let sources = [
        Source {
            id: Uuid::new_v4(),
            name: "Durfee".into(),
            description:
                "Durfee has an indoor rainforest room. The greenhouse complex opened in 1867."
                    .into(),
            document_id: None,
            attachment_id: None,
            page_number: None,
            is_ocr: false,
            is_text: false,
        },
        Source {
            id: Uuid::new_v4(),
            name: "Research greenhouse".into(),
            description: "The greenhouse supports plant research.".into(),
            document_id: None,
            attachment_id: None,
            page_number: None,
            is_ocr: false,
            is_text: false,
        },
    ];
    let result = answer_from_sources(&provider, "compare", &sources, true)
        .await
        .unwrap();
    assert!(matches!(result.status, AnswerStatus::Answered));
    assert_eq!(result.citations.len(), 3);
    assert_eq!(result.citations[0].artifact_id, sources[0].id);
    assert_eq!(result.citations[2].quote, sources[1].description);
    let artifacts = result.cited_artifacts();
    assert_eq!(artifacts.len(), 2);
    assert_eq!(artifacts[0].name, "Durfee");
    assert_eq!(
        artifacts[0].quotes,
        [
            "Durfee has an indoor rainforest room.",
            "The greenhouse complex opened in 1867."
        ]
    );
    assert_eq!(
        artifacts[1].quotes,
        ["The greenhouse supports plant research."]
    );
    let unsupported = answer_from_sources(&provider, "unsupported", &sources, false)
        .await
        .unwrap();
    assert!(matches!(
        unsupported.status,
        AnswerStatus::InsufficientEvidence
    ));
    assert!(unsupported.answer.is_none() && unsupported.citations.is_empty());
    for bad in ["forged quote", "wrong source"] {
        assert!(answer_from_sources(&provider, bad, &sources, false)
            .await
            .is_err());
    }
    let attachment_id = Uuid::new_v4();
    let pdf = [Source {
        id: Uuid::new_v4(),
        name: "Olver Design Building".into(),
        description: "CONSTRUCTION TYPE: IV".into(),
        document_id: Some(Uuid::new_v4()),
        attachment_id: Some(attachment_id),
        page_number: Some(2),
        is_ocr: false,
        is_text: false,
    }];
    let question = "What construction type does the Olver case study list?";
    assert!(answer_from_sources(&provider, question, &pdf, false)
        .await
        .is_err());
    provider.allow_pdf = true;
    let answer = answer_from_sources(&provider, question, &pdf, false)
        .await
        .unwrap();
    assert_eq!(answer.answer.as_deref(), Some("Type IV."));
    let json = serde_json::to_value(&answer).unwrap();
    assert_eq!(
        json["citations"][0]["pdf"]["attachment_id"],
        attachment_id.to_string()
    );
    assert_eq!(json["citations"][0]["pdf"]["page_number"], 2);
    let image = [Source {
        id: Uuid::new_v4(),
        name: "Campus sign".into(),
        description: "A line recognized from image pixels.".into(),
        document_id: Some(Uuid::new_v4()),
        attachment_id: Some(Uuid::new_v4()),
        page_number: None,
        is_ocr: true,
        is_text: false,
    }];
    assert!(matches!(
        provider.answer("Read the campus sign", &image).await,
        Err(ProviderError::InvalidResponse)
    ));
    let [image] = image;
    let caption = [Source {
        description: "Roof runoff goes into the rain garden.".into(),
        is_ocr: false,
        ..image
    }];
    provider.allow_pdf = false;
    let answer = answer_from_sources(&provider, "Where does the runoff go?", &caption, false)
        .await
        .unwrap();
    assert_eq!(answer.answer.as_deref(), Some("Into the rain garden."));
    assert_eq!(
        answer.citations[0].image_attachment_id,
        caption[0].attachment_id
    );
    assert!(!answer.citations[0].is_ocr);
    let [caption] = caption;
    let note = [Source {
        name: "Demo Alder Gate".into(),
        description: "The station has a floor pump with a pressure gauge.".into(),
        is_text: true,
        ..caption
    }];
    let question = "What pump is at Alder Gate?";
    assert!(matches!(
        provider.answer(question, &note).await,
        Err(ProviderError::InvalidResponse)
    ));
    provider.allow_text = true;
    let answer = answer_from_sources(&provider, question, &note, false)
        .await
        .unwrap();
    assert_eq!(
        answer.citations[0].text_attachment_id,
        note[0].attachment_id
    );
    assert!(answer.citations[0].image_attachment_id.is_none());
    server.abort();
}
