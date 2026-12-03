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

A synthesized OpenAI session event rejects a session without its id or with an extra field
    &{session}=    Create Dictionary    type=realtime    id=sess_1    object=realtime.session
    &{created}=    Create Dictionary    event_id=e1    type=session.created    session=${session}
    Validate OpenAI Session Event    ${created}
    Remove From Dictionary    ${session}    id
    Run Keyword And Expect Error    *id*missing*    Validate OpenAI Session Event    ${created}
    Set To Dictionary    ${session}    id=sess_1    undeclared=extra
    Run Keyword And Expect Error    *extra_forbidden*    Validate OpenAI Session Event    ${created}
    Remove From Dictionary    ${session}    undeclared
    Set To Dictionary    ${created}    undeclared=extra
    Run Keyword And Expect Error    *envelope*    Validate OpenAI Session Event    ${created}
