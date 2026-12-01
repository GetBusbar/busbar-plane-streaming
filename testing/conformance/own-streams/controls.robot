*** Settings ***
Resource    openai.resource

*** Test Cases ***
A synthesized OpenAI event rejects an extra field
    ${server}=    Event Adapter    RealtimeServerEvent
    ${client}=    Event Adapter    RealtimeClientEvent
    Run Keyword And Expect Error    *frame 1:*extra_forbidden*
    ...    Validate Bridge Transcript    ${CURDIR}/extra-field.jsonl    openai-gemini    ${client}    ${server}

A synthesized OpenAI client event rejects a nested extra field
    ${client}=    Event Adapter    RealtimeClientEvent
    &{session}=    Create Dictionary    type=realtime
    &{update}=    Create Dictionary    type=session.update    session=${session}
    Validate OpenAI Event    ${client}    ${update}
    Set To Dictionary    ${session}    undeclared=extra
    Run Keyword And Expect Error    *extra_forbidden*    Validate OpenAI Event    ${client}    ${update}
