module v_hs_2phase_nrz (
    input  logic        clk_a,
    input  logic        clk_b,
    input  logic        rst_a_n,
    input  logic        rst_b_n,
    input  logic        send_a,
    input  logic        alt_a_in,
    input  logic [15:0] data_in,
    input  logic        local_en,
    output logic        ready_a,
    output logic [15:0] data_out,
    output logic        valid_out,
    output logic        dbg_q
);
    logic        req_tog_a, alt_a;
    logic [15:0] data_a;
    logic        ack_sync1, ack_sync2;

    assign ready_a = (req_tog_a == ack_sync2);

    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            req_tog_a <= 1'b0;
            data_a    <= 16'd0;
            alt_a     <= 1'b0;
        end else begin
            alt_a <= alt_a_in;
            if (send_a && ready_a) begin
                req_tog_a <= ~req_tog_a;
                data_a    <= data_in;
            end
        end
    end

    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin ack_sync1 <= 1'b0; ack_sync2 <= 1'b0; end
        else          begin ack_sync1 <= ack_tog_b; ack_sync2 <= ack_sync1; end
    end

    logic req_sync1, req_sync2, ack_tog_b;
    logic [15:0] data_b;

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) req_sync1 <= 1'b0;
        else          req_sync1 <= req_tog_a; //@mut site=sync_s1 id=req dst=req_sync1 src=req_tog_a alt=alt_a sel=alt_a
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) req_sync2 <= 1'b0;
        else          req_sync2 <= req_sync1; //@mut site=sync_s2 id=req dst=req_sync2 s1=req_sync1 src=req_tog_a mask=local_en en=alt_a
    end

    wire new_req = (req_sync2 ^ ack_tog_b);

    //@mut-begin site=bus_raw_sync id=data dst_clk=clk_b dst_rst=rst_b_n src=data_a dst=data_b width=16
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) data_b <= 16'd0;
        else if (new_req) data_b <= data_a; //@mut site=qual_bypass id=data dst=data_b src=data_a
    end
    //@mut-end

    //@mut-begin site=reconv_inject clk=clk_b rst=rst_b_n src=req_tog_a peer=req_sync2 out=dbg_q local=local_en
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) dbg_q <= 1'b0;
        else          dbg_q <= local_en; //@mut site=s1_fanout id=req dst=dbg_q s1=req_sync1 local=local_en
    end
    //@mut-end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            ack_tog_b <= 1'b0;
            valid_out <= 1'b0;
        end else begin
            ack_tog_b <= req_sync2;
            valid_out <= new_req;
        end
    end

    assign data_out = data_b;
endmodule
