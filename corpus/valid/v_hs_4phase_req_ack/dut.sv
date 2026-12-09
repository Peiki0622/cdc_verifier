module v_hs_4phase_req_ack (
    input  logic        clk_a,
    input  logic        clk_b,
    input  logic        rst_a_n,
    input  logic        rst_b_n,
    input  logic        send_a,
    input  logic        alt_a_in,
    input  logic [15:0] data_in,
    input  logic        alt_b_in,
    input  logic        local_en,
    output logic        busy_a,
    output logic [15:0] data_out,
    output logic        valid_out,
    output logic        dbg_q
);
    logic        req_a, alt_a;
    logic [15:0] data_a;
    logic        ack_sync1, ack_sync2;

    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            req_a  <= 1'b0;
            data_a <= 16'd0;
            alt_a  <= 1'b0;
        end else begin
            alt_a <= alt_a_in;
            if (!req_a && !ack_sync2 && send_a) begin
                req_a  <= 1'b1;
                data_a <= data_in; //@mut site=hs_hold id=data dst=data_a src=data_in
            end else if (req_a && ack_sync2) begin
                req_a <= 1'b0;
            end
        end
    end
    assign busy_a = req_a | ack_sync2;

    // ack -> clk_a sync
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) ack_sync1 <= 1'b0;
        else          ack_sync1 <= ack_b; //@mut site=sync_s1 id=ack dst=ack_sync1 src=ack_b alt=alt_b sel=alt_b
    end
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) ack_sync2 <= 1'b0;
        else          ack_sync2 <= ack_sync1; //@mut site=sync_s2 id=ack dst=ack_sync2 s1=ack_sync1 src=ack_b
    end

    // req -> clk_b sync
    logic req_sync1, req_sync2, ack_b, alt_b;
    logic [15:0] data_b;

    //@mut-begin site=latch_cap id=req clk=clk_b q=req_sync1 src=req_a
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) req_sync1 <= 1'b0;
        else          req_sync1 <= req_a; //@mut site=sync_s1 id=req dst=req_sync1 src=req_a alt=alt_a sel=alt_a
    end
    //@mut-end

    always_ff @(posedge clk_b or negedge rst_b_n) begin //@mut site=s2_edge id=req clk=clk_b
        if (!rst_b_n) req_sync2 <= 1'b0;
        else          req_sync2 <= req_sync1; //@mut site=sync_s2 id=req dst=req_sync2 s1=req_sync1 src=req_a
    end

    wire cap_en = req_sync2 & ~ack_b;

    //@mut-begin site=bus_raw_sync id=data dst_clk=clk_b dst_rst=rst_b_n src=data_a dst=data_b width=16
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) data_b <= 16'd0;
        else if (cap_en) data_b <= data_a; //@mut site=qual_bypass id=data dst=data_b src=data_a
    end
    //@mut-end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            ack_b     <= 1'b0;
            alt_b     <= 1'b0;
            valid_out <= 1'b0;
            dbg_q     <= 1'b0;
        end else begin
            ack_b     <= req_sync2;
            alt_b     <= alt_b_in;
            valid_out <= cap_en;
            dbg_q     <= local_en; //@mut site=s1_fanout id=req dst=dbg_q s1=req_sync1 local=local_en
        end
    end

    assign data_out = data_b;
endmodule
