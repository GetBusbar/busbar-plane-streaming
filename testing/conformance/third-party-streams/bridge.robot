*** Settings ***
Resource    openai.resource

*** Variables ***
${REPLAYS}    ${CURDIR}/../../voice-capture/replays/openai
@{PAIRS}      openai-gemini    gemini-openai    twilio-openai    openai-openai

*** Test Cases ***
Every synthesized OpenAI frame in the S3 replay inventory conforms
    ${client}=    Event Adapter    RealtimeClientEvent
    ${server}=    Event Adapter    RealtimeServerEvent
    ${json}=    Import Module    json
    ${text}=    Get File    ${REPLAYS}/index.json
    ${index}=    Call Method    ${json}    loads    ${text}
    ${pairs}=    Get Dictionary Keys    ${index}
    Lists Should Be Equal    ${pairs}    ${PAIRS}    ignore_order=${True}
    ${root}=    Import Module    pathlib
    ${root}=    Call Method    ${root}    Path    ${REPLAYS}
    @{expected}=    Create List
    FOR    ${pair}    IN    @{PAIRS}
        ${sessions}=    Get From Dictionary    ${index}    ${pair}
        Should Be True    isinstance($sessions, list) and len($sessions) > 0
        FOR    ${session}    IN    @{sessions}
            Should Match Regexp    ${session}    ^[a-zA-Z0-9_-]+$
            ${file}=    Call Method    ${root}    joinpath    ${pair}    ${session}    transcript.jsonl
            Append To List    ${expected}    ${file}
            ${frames}=    Read Transcript    ${file}
            FOR    ${frame}    IN    @{frames}
                IF    $frame["dir"] == "client"
                    Should Not Be Equal    ${pair}    openai-gemini
                    Validate OpenAI Event    ${client}    ${frame}[event]
                ELSE
                    Should Be True    $pair in ("openai-gemini", "openai-openai")
                    Validate OpenAI Event    ${server}    ${frame}[event]
                END
            END
        END
    END
    ${files}=    Call Method    ${root}    rglob    *.jsonl
    ${actual}=    Convert To List    ${files}
    Lists Should Be Equal    ${actual}    ${expected}    ignore_order=${True}
